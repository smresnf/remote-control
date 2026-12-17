use super::*;
use super::connection::{RELAY_TRY, Route, testing_relay};
use super::control::{
    coalesce_ctrl, drain_stale_inputs_for_reconnect, encode_stamped_batch, spawn_ctrl_read,
    spawn_watchdog,
};
#[cfg(windows)]
use super::decode::render_loop;
use super::stats::{script_loop, stats_loop};

fn is_blocking_hint(hint: u8) -> bool {
    !matches!(hint, crate::proto::HINT_NONE | crate::proto::HINT_ELEVATED)
}

fn is_handoff_close(conn: &Connection) -> bool {
    matches!(
        conn.close_reason(),
        Some(ConnectionError::ApplicationClosed(c)) if c.error_code.into_inner() == u64::from(net::CLOSE_HANDOFF)
    )
}

fn terminal_close_code(reason: &ConnectionError) -> Option<u32> {
    if let ConnectionError::ApplicationClosed(c) = reason {
        let code = c.error_code.into_inner() as u32;
        if matches!(
            code,
            net::CLOSE_DENIED
                | net::CLOSE_NOT_MET
                | net::CLOSE_BUSY
                | net::CLOSE_LOCKED
                | net::CLOSE_DISCONNECTED
                | net::CLOSE_STOPPED
                | crate::proto::CLOSE_DISPLAY_UNAVAILABLE
                | crate::proto::CLOSE_CAPTURE_FAILED
                // Asked its user again and got no answer: asking once more
                // would only pop the question up again.
                | net::CLOSE_NO_ANSWER
        ) {
            return Some(code);
        }
    }
    None
}

async fn check_terminal_refusal(conn: &Connection) -> Option<ConnectionError> {
    if conn.close_reason().is_none() {
        let _ = tokio::time::timeout(Duration::from_millis(300), conn.closed()).await;
    }
    conn.close_reason().filter(|reason| terminal_close_code(reason).is_some())
}

#[derive(Debug, PartialEq, Eq)]
enum ReconnectRefusal {
    CloseImmediately(String),
    NotifyAndClose(String),
}

fn reconnect_refusal_action(
    detached: bool,
    reason: &ConnectionError,
    privacy_err: Option<&str>,
) -> ReconnectRefusal {
    let why = refusal(reason.clone(), privacy_err)
        .unwrap_or_else(|| tr("对方结束了会话", "Session ended by remote PC").to_owned());
    if detached && terminal_close_code(reason) == Some(crate::proto::CLOSE_DISPLAY_UNAVAILABLE) {
        ReconnectRefusal::CloseImmediately(why)
    } else {
        ReconnectRefusal::NotifyAndClose(why)
    }
}

/// Why a running session is dialed again by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rejoin {
    /// The host is moving the session to its background service (`CLOSE_HANDOFF`).
    Handoff,
    /// Old frames have been revoked; this same window waits for its own parent.
    Privacy,
    /// The host went silent or the connection broke without the host saying why.
    Lost,
}

/// Whether a session that ended with `reason` is dialed again. A host that
/// closed with a reason of its own (refused, busy, locked, 断开, stopped,
/// shutting down...) is not, and neither is a close from this side.
pub(super) fn privacy_rebind(reason: &ConnectionError) -> bool {
    matches!(reason, ConnectionError::ApplicationClosed(c) if c.error_code.into_inner() ==
        u64::from(crate::proto::CLOSE_DISPLAY_UNAVAILABLE) && c.reason.as_ref() == crate::host::POPOUT_REBIND)
}

// A temporary CCD/driver refusal can settle without the parent roster changing. Retry
// twice on the identical authorized route; then park until the parent publishes again.
fn park_refused_scope(reason: &ConnectionError, attempt: u64, bound: &mut u64, retries: &mut (u64,u8)) -> bool {
    let ConnectionError::ApplicationClosed(c) = reason else { return false };
    if c.error_code.into_inner() != u64::from(crate::proto::CLOSE_DISPLAY_UNAVAILABLE)
        || matches!(c.reason.as_ref(), crate::host::POPOUT_CAPTURE_UNAVAILABLE | crate::host::POPOUT_CAPTURE_INTERRUPTED)
    {
        return false;
    }
    if retries.0 != attempt { *retries = (attempt, 0); }
    if c.reason.as_ref() == crate::host::POPOUT_LAYOUT_BUSY && retries.1 < 2 { retries.1 += 1; }
    else { *bound = attempt; }
    true
}

pub(super) fn rejoin_for(reason: &ConnectionError, silent: bool) -> Option<Rejoin> {
    if terminal_close_code(reason).is_some() { return None; }
    if silent {
        return Some(Rejoin::Lost);
    }
    match reason {
        ConnectionError::ApplicationClosed(c) if c.error_code.into_inner() == u64::from(net::CLOSE_HANDOFF) => Some(Rejoin::Handoff),
        ConnectionError::TimedOut | ConnectionError::Reset | ConnectionError::ConnectionClosed(_) | ConnectionError::TransportError(_) => {
            Some(Rejoin::Lost)
        }
        _ => None,
    }
}

/// How long a session is dialed again before the window gives up.
const REJOIN_FOR: Duration = Duration::from_secs(45);

/// Wait before redial `tries` (1-based) after the connection was lost:
/// 0.5, 1, 2, 2... s.
fn rejoin_backoff(tries: u32) -> Duration {
    Duration::from_millis(500u64 << tries.saturating_sub(1).min(2))
}

fn make_sim(a: &ViewArgs) -> Option<crate::lossim::LossSim> {
    (a.sim_loss > 0.0).then(|| crate::lossim::LossSim::new(a.sim_loss, a.sim_burst, now_us() ^ 0x9E37_79B9_7F4A_7C15))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_connected(
    rt: &tokio::runtime::Runtime,
    a: &ViewArgs,
    mut route: Route,
    initial_conn: &Connection,
    t_start: Instant,
    caps: u8,
    proof: String,
) -> Result<()> {
    let _timer = crate::audio::TimerPeriodGuard::enter(1);
    let mut conn = initial_conn.clone();
    if let Some(dir) = &a.cursor_dump {
        std::fs::create_dir_all(dir)?;
        window::set_cursor_dump(dir.clone());
    }
    let (k, addr, rtt) = net::selected_path(&conn);
    log!("connected in {} ms via {} {addr} (rtt {rtt:.0} ms)", t_start.elapsed().as_millis(), net::path_label(k));

    let input_epoch = Instant::now();
    let (stamped_tx, mut ctrl_rx) = mpsc::unbounded_channel::<StampedMsg>();
    let ctrl_tx = CtrlTx::new(stamped_tx.clone(), input_epoch);
    let (plain_tx, mut plain_rx) = mpsc::unbounded_channel::<Msg>();
    rt.spawn(async move {
        while let Some(m) = plain_rx.recv().await {
            if stamped_tx.send(StampedMsg::plain(m)).is_err() {
                break;
            }
        }
    });
    let (writer_tx, mut writer_rx) = mpsc::unbounded_channel::<Option<(SendStream, bool)>>();
    rt.spawn(async move {
        // Coalesce high-polling-rate mouse moves (e.g. 500–1000 Hz gaming mice)
        // to ~125 Hz during continuous motion while sending the first move
        // after idle immediately (0 ms) and flushing any pending move right
        // before clicks, keys, or wheels. Prevents both half-duplex Wi-Fi
        // uplink floods and Windows 11 Explorer/WebView2 drag stutter.
        const MOUSE_PACE: Duration = Duration::from_millis(8);
        let mut current: Option<SendStream> = None;
        let mut batch: Vec<StampedMsg> = Vec::with_capacity(16);
        let mut wire: Vec<u8> = Vec::with_capacity(256);
        let mut pending_move: Option<(u16, u16, Option<u32>)> = None;
        let mut last_move_sent: Option<Instant> = None;
        loop {
            tokio::select! {
                biased;
                w = writer_rx.recv() => match w {
                    Some(Some((mut stream, lock_keys))) => {
                        window::enable_lock_keys(false);
                        pending_move = None;
                        last_move_sent = None;
                        // Prioritize input/control ahead of audio and clipboard streams.
                        let _ = stream.set_priority(100);
                        // Drop queued pre-reconnect inputs so stale clicks/keys never
                        // land on a brand-new host InputGuard with no baseline yet,
                        // while preserving non-input control messages (Throttle,
                        // ClipOffer, Quality, RequestKeyframe, etc.).
                        #[cfg(windows)]
                        window::reset_pointer_and_drain(|| drain_stale_inputs_for_reconnect(&mut ctrl_rx, &mut batch));
                        #[cfg(not(windows))]
                        drain_stale_inputs_for_reconnect(&mut ctrl_rx, &mut batch);
                        if !batch.is_empty() {
                            wire.clear();
                            encode_stamped_batch(&mut wire, batch.drain(..));
                            if stream.write_all(&wire).await.is_err() {
                                current = None;
                                continue;
                            }
                        }
                        current = Some(stream);
                        window::enable_lock_keys(lock_keys);
                    }
                    Some(None) => {
                        window::enable_lock_keys(false);
                        pending_move = None;
                        last_move_sent = None;
                        current = None;
                    }
                    None => break,
                },
                m = ctrl_rx.recv() => {
                    let Some(first) = m else { break };
                    batch.clear();
                    batch.push(first);
                    while let Ok(next) = ctrl_rx.try_recv() {
                        batch.push(next);
                    }
                    if current.is_none() {
                        batch.clear();
                        pending_move = None;
                        continue;
                    }
                    let now = input_epoch.elapsed().as_millis() as u64;
                    if pending_move.is_some_and(|(_, _, t)| !window::game_mouse::accepts_motion(false, t, now)) {
                        pending_move = None;
                    }
                    batch.retain(|p| match p.msg {
                        Msg::LockKeys { .. } => window::lock_keys_enabled(),
                        Msg::MouseMove { .. } => window::game_mouse::accepts_motion(false, p.tick_ms, now),
                        Msg::MouseDelta { .. } => window::game_mouse::accepts_motion(true, p.tick_ms, now),
                        _ => true,
                    });
                    if batch.is_empty() { continue; }
                    coalesce_ctrl(&mut batch);
                    if batch.len() == 1
                        && let Msg::MouseMove { x, y } = batch[0].msg
                    {
                        let tick_ms = batch[0].tick_ms;
                        if last_move_sent.is_some_and(|t| t.elapsed() < MOUSE_PACE) {
                            pending_move = Some((x, y, tick_ms));
                            continue;
                        }
                        pending_move = None;
                        last_move_sent = Some(Instant::now());
                    } else {
                        if let Some((px, py, ptick)) = pending_move.take()
                            && !matches!(batch.first().map(|item| &item.msg), Some(Msg::MouseMove { .. }))
                        {
                            batch.insert(0, StampedMsg { msg: Msg::MouseMove { x: px, y: py }, tick_ms: ptick });
                        }
                        if batch.iter().any(|item| matches!(item.msg, Msg::MouseMove { .. })) {
                            last_move_sent = Some(Instant::now());
                        }
                    }
                    if let Some(s) = current.as_mut() {
                        wire.clear();
                        #[cfg(target_os = "macos")]
                        for p in &mut batch {
                            window::game_mouse::prepare_wire(&mut p.msg);
                        }
                        encode_stamped_batch(&mut wire, batch.drain(..));
                        if s.write_all(&wire).await.is_err() {
                            window::enable_lock_keys(false);
                            current = None;
                            pending_move = None;
                        }
                    } else {
                        batch.clear();
                    }
                }
                _ = async {
                    let due = last_move_sent.map_or_else(Instant::now, |t| t + MOUSE_PACE);
                    tokio::time::sleep_until(tokio::time::Instant::from_std(due)).await;
                }, if pending_move.is_some() => {
                    if let Some((x, y, tick_ms)) = pending_move.take()
                        && window::game_mouse::accepts_motion(false, tick_ms, input_epoch.elapsed().as_millis() as u64)
                    {
                        last_move_sent = Some(Instant::now());
                        if let Some(s) = current.as_mut() {
                            wire.clear();
                            encode_stamped_batch(
                                &mut wire,
                                std::iter::once(StampedMsg { msg: Msg::MouseMove { x, y }, tick_ms }),
                            );
                            if s.write_all(&wire).await.is_err() {
                                window::enable_lock_keys(false);
                                current = None;
                            }
                        }
                    }
                }
            }
        }
    });

    let (caps, mut hello_caps) = watch::channel(caps);
    let sh = Arc::new(Shared {
        ctrl: ctrl_tx.clone(),
        caps,
        active_conn: Mutex::new(conn.clone()),
        active_ep: Mutex::new(route.ep.clone()),
        reconnecting: AtomicBool::new(false),
        quit: AtomicBool::new(false),
        render: Mutex::default(),
        host: Mutex::default(),
        input_rtt: Mutex::default(),
        probe: Mutex::default(),
        first_present: Once::new(),
        last_picture: Mutex::default(),
        last_heard: Mutex::new(Instant::now()),
        silent: AtomicBool::new(false),
        shot: Mutex::default(),
        waiting: AtomicBool::new(false),
        paused: PauseStatus::default(),
        hint: Default::default(),
        no_sas: Mutex::default(),
        gamepad: Mutex::default(),
        gamepad_ready: Arc::new(AtomicBool::new(false)),
    });
    let id = a.id.to_string();
    crate::quality::start(&id, a.fps, a.mbps);
    crate::quality::line_used(route.relay_only, !a.relay_only);
    let (line_tx, mut line_rx) = mpsc::unbounded_channel::<bool>();
    if !route.link.own().is_empty() {
        crate::quality::connect_line(line_tx);
    }
    let init_screen = crate::quality::screen();
    crate::quality::connect(plain_tx.clone());
    let primary = a.display.is_none();
    if primary {
        crate::audio::config::start(&id);
        crate::audio::config::connect(plain_tx.clone());
    }
    let (audio_tx, audio_rx) = mpsc::unbounded_channel::<bytes::Bytes>();
    let audio_stop = Arc::new(AtomicBool::new(false));
    let audio_reset = Arc::new(AtomicBool::new(false));
    let audio_player = if primary {
        let (stop, reset) = (audio_stop.clone(), audio_reset.clone());
        Some(std::thread::Builder::new().name("audio-play".into()).spawn(move || {
            crate::audio::wasapi::Player::run_with_reset(audio_rx, stop, reset);
        })?)
    } else { None };

    let frames = Arc::new(FrameQueue::default());
    let counters = Arc::new(Mutex::new(RxCounters::default()));
    let sim = make_sim(a);
    if let Some(s) = &sim {
        log!("simulated loss: {} of the video datagrams", s.describe());
    }

    // Without a confirmation the picture information comes within a second;
    // with one, after the host's user answered (30 s at most). A host that
    // says why no picture can come (locked, no display) gets the window at
    // once, at a size of its own until the picture comes.
    let mut handoff_deadline: Option<Instant> = None;
    let mut bound_scope = crate::popout_link::revision();
    let (sw, sh_, encoder, mut read_handle, mut video_handle, mut uni_handle, first_video) = loop {
        let first_video = rc_viewer::session::FirstVideo::default();
        let mut open_err: Option<String> = None;
        let mut privacy_error = None;
        let streams = match rt.block_on(conn.open_bi()) {
            Ok((mut send, recv)) => {
                if primary {
                    window::reset_vdisplay_memory();
                    window::reset_session_monitor_dpi();
                }
                let choice = crate::quality::choice();
                let restore = if primary { crate::quality::restore_vdisplays(&id, a.view_only) } else { Vec::new() };
                let hello = desktop_hello(&mut hello_caps, proof.clone(), choice.quality(init_screen), hello_vdisplay(&id, a.view_only), restore);
                match rt.block_on(async {
                    send.write_all(&hello.encode()).await?;
                    if primary { send.write_all(&Msg::Audio(crate::audio::config::choice()).encode()).await } else { Ok(()) }
                }) {
                    Ok(()) => Some((send, recv)),
                    Err(e) => {
                        open_err = Some(format!("{}: {e:#}", crate::i18n::tr("发送连接请求失败", "Failed to send connection request")));
                        None
                    }
                }
            }
            Err(e) => {
                open_err = Some(format!("{}: {e:#}", crate::i18n::tr("打开控制通道失败", "Failed to open control channel")));
                None
            }
        };

        let mut got: Option<(u32, u32, String, AbortHandle, tokio::task::JoinHandle<()>, AbortHandle)> = None;
        if let Some((send, recv)) = streams {
            sh.hint.store(crate::proto::HINT_NONE, Ordering::SeqCst);
            window::set_no_display(false);
            sh.waiting.store(false, Ordering::SeqCst);
            window::set_privacy_screen(false, String::new(), true);
            let (info_tx, mut info_rx) = mpsc::unbounded_channel::<(u32, u32, String)>();
            let clip = if !primary { None } else {
                let _rt = rt.enter();
                match ClipSync::start_clip(&conn, plain_tx.clone(), false, false) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        log!("clipboard sharing off: {e:#}");
                        None
                    }
                }
            };
            let u_handle = rt
                .spawn(crate::uni_demux::accept_uni_loop(
                    conn.clone(),
                    clip.as_ref().map(Arc::downgrade),
                    primary.then(|| audio_tx.clone()),
                ))
                .abort_handle();
            let (r_handle, lock_keys, dpi) = spawn_ctrl_read(rt.handle(), sh.clone(), recv, clip, info_tx, route.public_pause_route(&conn), !a.view_only);
            let v_handle = rt
                .spawn(video_rx::run(conn.clone(), frames.clone(), first_video.received.clone(), plain_tx.clone(), counters.clone(), make_sim(a), primary.then(|| audio_tx.clone())));
            let asked = Instant::now();
            let res = rt.block_on(async {
                loop {
                    if sh.paused.load(Ordering::SeqCst) || is_blocking_hint(sh.hint.load(Ordering::SeqCst)) {
                        break Ok((1280, 720, String::new()));
                    }
                    let limit = if sh.waiting.load(Ordering::SeqCst) { 40 } else { 10 };
                    if conn.close_reason().is_some() || asked.elapsed() > Duration::from_secs(limit) {
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        let msg = if is_en() {
                            format!("No video from remote PC within {limit}s")
                        } else {
                            format!("对方 {limit} 秒内没有发来画面")
                        };
                        break Err(msg);
                    }
                    tokio::select! {
                        r = info_rx.recv() => {
                            if let Some(i) = r {
                                break Ok(i);
                            }
                        }
                        _ = conn.closed() => {}
                        _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                    }
                }
            });
            match res {
                Ok((w, h, enc)) => {
                    *sh.active_conn.lock().unwrap() = conn.clone();
                    *sh.last_heard.lock().unwrap() = Instant::now();
                    let _ = writer_tx.send(Some((send, lock_keys.load(Ordering::Acquire))));
                    dpi.lock().unwrap().connected(&sh.ctrl);
                    if window::privacy_allowed() && !window::detached() {
                        let _ = sh.ctrl.send(Msg::SetLockOnDisconnect {
                            on: crate::quality::lock_on_disconnect(),
                        });
                    }
                    window::game_mouse::connected(true);
                    got = Some((w, h, enc, r_handle, v_handle, u_handle));
                }
                Err(fallback_why) => {
                    r_handle.abort();
                    v_handle.abort();
                    u_handle.abort();
                    if conn.close_reason().is_none() {
                        conn.close(0u32.into(), b"timeout");
                    }
                    // This control stream cleared the previous attempt's state before reading.
                    privacy_error = window::privacy_error();
                    open_err = Some(fallback_why);
                }
            }
        } else {
            rt.block_on(async {
                if conn.close_reason().is_none() {
                    let _ = tokio::time::timeout(Duration::from_millis(300), conn.closed()).await;
                }
            });
        }

        if let Some((w, h, enc, r_h, v_h, u_h)) = got {
            break (w, h, enc, r_h, v_h, u_h, first_video);
        }

        if is_handoff_close(&conn) {
            let dl = *handoff_deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(45));
            log!("host is handing off during initial connect; retrying...");
            conn = rt.block_on(async {
                loop {
                    let now = Instant::now();
                    if now >= dl {
                        return Err(anyhow!("{}", close_text(net::CLOSE_HANDOFF)));
                    }
                    tokio::time::sleep(Duration::from_secs(1).min(dl - now)).await;
                    route.refresh_from_node().await;
                    match route.dial(Duration::from_secs(5)).await {
                        net::DialResult::Connected(c) => return Ok(c),
                        net::DialResult::Failed(e) => log!("initial handoff reconnect dial failed: {e:#}"),
                        net::DialResult::TimedOut => log!("initial handoff reconnect dial timed out"),
                    }
                }
            })?;
            continue;
        }
        let closed = conn.close_reason();
        if a.private_display && closed.as_ref().is_some_and(|r|
            matches!(r, ConnectionError::ApplicationClosed(c) if c.error_code.into_inner() == u64::from(crate::proto::CLOSE_DISPLAY_UNAVAILABLE)
                && c.reason.as_ref() == crate::host::POPOUT_CAPTURE_UNAVAILABLE)) {
            println!("@popout-capture-failed {}", std::process::id());
        }
        bail!("{}", closed.and_then(|r| refusal(r, privacy_error.as_deref()))
            .or(open_err).unwrap_or_else(|| tr("连接失败", "Connection failed").into()));
    };

    log!("stream {sw}x{sh_}, host encoder {encoder}");
    sh.paused.report_connected(status);
    let wstate = WindowState::new(ctrl_tx.clone(), (sw, sh_), !a.view_only, a.hook_test);
    if primary && !a.view_only {
        *sh.gamepad.lock().unwrap() = Some(Arc::new(crate::gamepad::GamepadViewer::start(
            ctrl_tx.clone(),
            wstate.focused.clone(),
            sh.gamepad_ready.clone(),
        )));
    }
    let title = a.name.clone().unwrap_or_else(|| a.id.fmt_short().to_string());
    #[cfg(windows)]
    window::set_inject_loop_guard(crate::keys::inject_tag(&id, route.ep.id().as_bytes()));
    let hwnd = window::create(wstate.clone(), &title, window::initial_client_size((sw, sh_)))?;
    #[cfg(windows)]
    let hwnd_raw = hwnd.0 as isize;
    #[cfg(windows)]
    {
        let frames_wake = frames.clone();
        window::set_resize_wake(Arc::new(move || frames_wake.wake()));
    }
    {
        let frames_wake = frames.clone();
        window::set_cursor_wake(Arc::new(move || frames_wake.wake()));
    }

    let render = {
        let (sh, frames) = (sh.clone(), frames.clone());
        std::thread::Builder::new().name("render".into()).spawn(move || {
            #[cfg(windows)]
            let r = render_loop(&sh, frames, HWND(hwnd_raw as *mut _));
            #[cfg(not(windows))]
            let r = render::render_loop(&sh, frames, hwnd);
            if let Err(e) = r {
                let why = format!("{}: {e:#}", tr("本机无法显示远程画面", "This PC cannot display the remote picture"));
                log!("render: {e:#}");
                sh.quit.store(true, Ordering::Release);
                status(&format!("closed\t{why}"));
                crate::toolbar::closed(&why);
                std::thread::sleep(CLOSED_NOTICE);
                window::close();
            }
        })?
    };
    {
        let sh = sh.clone();
        rt.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(200));
            while !sh.quit.load(Ordering::Relaxed) {
                tick.tick().await;
                let _ = sh.ctrl.send(Msg::Ping { t_us: now_us() });
            }
        });
    }
    {
        let (sh, wstate, counters) = (sh.clone(), wstate.clone(), counters.clone());
        let (csv, seconds, probe, from_lobby) = (a.csv.clone(), a.seconds, a.probe, route.link.from_lobby);
        rt.spawn(async move {
            if let Err(e) = stats_loop(sh, wstate, counters, encoder, csv, seconds, probe, from_lobby).await {
                log!("stats: {e:#}");
            }
        });
    }
    {
        let (sh, wstate, proof, plain_tx, writer_tx, frames, counters, audio_tx, audio_reset) = (
            sh.clone(),
            wstate.clone(),
            proof.clone(),
            plain_tx.clone(),
            writer_tx.clone(),
            frames.clone(),
            counters.clone(),
            audio_tx.clone(),
            audio_reset.clone(),
        );
        let sim_loss = a.sim_loss;
        let sim_burst = a.sim_burst;
        let view_only = a.view_only;
        let paired_child = a.popout_pipe && !primary;
        let dev_id = id.clone();
        let rt_handle = rt.handle().clone();
        rt.spawn(async move {
            let mut watchdog_handle = spawn_watchdog(&rt_handle, sh.clone(), conn.clone(), first_video);
            loop {
                let mut codec_change = false;
                let switch_to = tokio::select! {
                    biased;
                    reason = conn.closed() => Err(reason),
                    Ok(()) = hello_caps.changed() => {
                        codec_change = true;
                        conn.close(0u32.into(), b"retry");
                        Err(conn.closed().await)
                    }
                    Some(want) = line_rx.recv() => Ok(want),
                };
                let handoff_wait = switch_to.is_err();
                let mut rejoin: Option<Rejoin> = None;
                match switch_to {
                    Ok(want) if want == route.relay_only => continue,
                    Ok(want) => {
                        window::game_mouse::connected(false);
                        log!("route: {}; connecting again", if want { "relay only" } else { "auto" });
                        HOST_POPOUTS.store(false, Ordering::Release);
                        HOST_PRIVATE_SWITCH.store(false, Ordering::Release);
                        clear_private_popout();
                        sh.reconnecting.store(true, Ordering::SeqCst);
                        sh.paused.begin_reconnect(status);
                        crate::toolbar::update(
                            crate::toolbar::Tone::Fair,
                            tr("正在切换线路…", "Switching route…").into(),
                            vec![],
                            true,
                        );
                        let _ = writer_tx.send(None);
                        read_handle.abort();
                        video_handle.abort();
                        uni_handle.abort();
                        watchdog_handle.abort();
                        conn.close(0u32.into(), b"route");
                        if let Err(e) = route.switch(want).await {
                            log!("route: {e:#}; back to the one before");
                            let back = !want;
                            if let Err(e) = route.switch(back).await {
                                log!("route: {e:#}");
                                status(&format!("closed\t{}", tr("连接已断开", "Disconnected")));
                                crate::toolbar::closed(tr("连接已断开", "Disconnected"));
                                tokio::time::sleep(CLOSED_NOTICE).await;
                                window::close();
                                return;
                            }
                            crate::quality::line_used(back, true);
                        }
                        *sh.active_ep.lock().unwrap() = route.ep.clone();
                    }
                    Err(reason) => {
                        window::game_mouse::connected(false);
                        let silent = sh.silent.load(Ordering::SeqCst);
                        let leaving = sh.quit.load(Ordering::Relaxed) || wstate.closed.load(Ordering::Relaxed);
                        let why = if leaving { None } else if codec_change && matches!(reason, ConnectionError::LocallyClosed) {
                            Some(Rejoin::Lost)
                        } else if paired_child && privacy_rebind(&reason) {
                            Some(Rejoin::Privacy)
                        } else { rejoin_for(&reason, silent) };
                        let Some(why_rejoin) = why else {
                            if window::detached()
                                && terminal_close_code(&reason) == Some(crate::proto::CLOSE_DISPLAY_UNAVAILABLE)
                            {
                                log!("detached display closed/unavailable; closing window immediately");
                                status(&format!("closed\t{}", why_closed(&reason).unwrap_or_else(|| close_text(crate::proto::CLOSE_DISPLAY_UNAVAILABLE).into())));
                                window::close();
                                return;
                            }
                            let why = why_closed(&reason).or_else(|| silent.then(|| silent_text().into()));
                            let Some(why) = why else { return };
                            let since = sh.last_picture.lock().unwrap().map_or(f64::NAN, |t| t.elapsed().as_secs_f64());
                            log!("connection closed: {reason} ({why}); last picture {since:.2} s before");
                            status(&format!("closed\t{why}"));
                            crate::toolbar::closed(&why);
                            tokio::time::sleep(CLOSED_NOTICE).await;
                            window::close();
                            return;
                        };
                        rejoin = Some(why_rejoin);
                        let text = match why_rejoin {
                            Rejoin::Privacy => {
                                popout_picture_wait(true);
                                frames.wake();
                                tr("窗口已暂停，等待此屏可用", "Window paused until this display is available")
                            }
                            Rejoin::Handoff => {
                                log!("host is handing off (CLOSE_HANDOFF); reconnecting...");
                                tr("对方正在切换后台服务，正在重连…", "Remote PC switching to service, reconnecting…")
                            }
                            Rejoin::Lost if codec_change => tr("正切换至 H.264 软件解码…", "Switching to H.264 software decoding…"),
                            Rejoin::Lost => {
                                log!("connection lost ({}); reconnecting...", if silent { "host silent".to_string() } else { reason.to_string() });
                                tr("连接中断，正在重连…", "Connection lost, reconnecting…")
                            }
                        };
                        HOST_POPOUTS.store(false, Ordering::Release);
                        HOST_PRIVATE_SWITCH.store(false, Ordering::Release);
                        clear_private_popout();
                        sh.reconnecting.store(true, Ordering::SeqCst);
                        sh.paused.begin_reconnect(status);
                        crate::toolbar::update(crate::toolbar::Tone::Fair, text.into(), vec![], true);
                        let _ = writer_tx.send(None);
                        read_handle.abort();
                        video_handle.abort();
                        uni_handle.abort();
                        watchdog_handle.abort();
                    }
                }

                let rescope = rejoin == Some(Rejoin::Privacy);
                if rescope {
                    // Close the old producer completely before discarding any old queued video.
                    let _ = (&mut video_handle).await;
                    let _ = frames.take_wait(Duration::ZERO);
                }
                let started = Instant::now();
                let deadline = started + REJOIN_FOR;
                let mut tries = 0u32;
                let mut terminal_reason: Option<ConnectionError> = None;
                let mut reconnected = None;
                let mut attempt_scope = bound_scope;
                let mut layout_retries = (bound_scope, 0);
                loop {
                    if sh.quit.load(Ordering::Relaxed) || wstate.closed.load(Ordering::Relaxed) {
                        return;
                    }
                    let now = Instant::now();
                    if !rescope && now >= deadline { break; }
                    if rescope {
                        if crate::popout_link::ended() {
                            crate::toolbar::update(crate::toolbar::Tone::Fair, tr("主窗口已断开，此窗口已暂停", "Parent disconnected; this window is paused").into(), vec![], true);
                            return;
                        }
                        let pin = window::pinned_display().unwrap_or_default();
                        let Some((revision, grant)) = crate::popout_link::next(bound_scope, &pin) else {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            continue;
                        };
                        attempt_scope = revision;
                        *CHILD_GRANT.lock().unwrap() = grant;
                    }
                    if route.relay_only && !testing_relay() && started.elapsed() >= RELAY_TRY {
                        log!("no connection through the relay in {} s: 自动 instead", RELAY_TRY.as_secs());
                        crate::toolbar::update(
                            crate::toolbar::Tone::Fair,
                            tr("中转连不上，改回自动…", "Relay unreachable, back to Auto…").into(),
                            vec![],
                            true,
                        );
                        if let Err(e) = route.switch(false).await {
                            log!("route: {e:#}");
                            break;
                        }
                        *sh.active_ep.lock().unwrap() = route.ep.clone();
                        crate::quality::line_used(false, true);
                    }
                    // The first try at once after a 线路 change or a lost
                    // connection (then 0.5, 1, 2 s apart); the host handing
                    // off needs a moment first.
                    let wait = match rejoin {
                        Some(Rejoin::Lost) => rejoin_backoff(tries),
                        _ => Duration::from_secs(1),
                    };
                    if tries > 0 || rejoin == Some(Rejoin::Handoff) {
                        tokio::time::sleep(if rescope { wait } else { wait.min(deadline.saturating_duration_since(now)) }).await;
                    }
                    tries += 1;
                    if sh.quit.load(Ordering::Relaxed) || wstate.closed.load(Ordering::Relaxed) {
                        return;
                    }

                    route.refresh_from_node().await;
                    if sh.quit.load(Ordering::Relaxed) || wstate.closed.load(Ordering::Relaxed) {
                        return;
                    }

                    let new_conn = match route.dial(Duration::from_secs(5)).await {
                        net::DialResult::Connected(c) => c,
                        net::DialResult::Failed(e) => {
                            log!("reconnect dial failed: {e:#}");
                            continue;
                        }
                        net::DialResult::TimedOut => {
                            log!("reconnect dial timed out");
                            continue;
                        }
                    };
                    let (mut new_send, new_recv) = match tokio::time::timeout(Duration::from_secs(5), new_conn.open_bi()).await {
                        Ok(Ok(s)) => s,
                        Ok(Err(e)) => {
                            log!("reconnect open_bi failed: {e:#}");
                            if let Some(reason) = check_terminal_refusal(&new_conn).await {
                                if rescope && park_refused_scope(&reason, attempt_scope, &mut bound_scope, &mut layout_retries) { continue; }
                                terminal_reason = Some(reason);
                                break;
                            }
                            new_conn.close(0u32.into(), b"retry");
                            continue;
                        }
                        Err(_) => {
                            log!("reconnect open_bi timed out");
                            new_conn.close(0u32.into(), b"retry");
                            continue;
                        }
                    };

                    let choice = crate::quality::choice();
                    let screen = match crate::quality::screen() {
                        s if s.size == (0, 0) => init_screen,
                        s => s,
                    };
                    if primary {
                        window::reset_vdisplay_memory();
                        window::reset_session_monitor_dpi();
                    }
                    let quality = choice.quality(screen);
                    let restore = if primary { crate::quality::restore_vdisplays(&dev_id, view_only) } else { Vec::new() };
                    let hello = desktop_hello(&mut hello_caps, proof.clone(), quality, hello_vdisplay(&dev_id, view_only), restore);
                    if let Err(e) = async {
                        new_send.write_all(&hello.encode()).await?;
                        if primary { new_send.write_all(&Msg::Audio(crate::audio::config::choice()).encode()).await } else { Ok(()) }
                    }
                    .await
                    {
                        log!("reconnect send hello failed: {e:#}");
                        if let Some(reason) = check_terminal_refusal(&new_conn).await {
                            if rescope && park_refused_scope(&reason, attempt_scope, &mut bound_scope, &mut layout_retries) { continue; }
                            terminal_reason = Some(reason);
                            break;
                        }
                        new_conn.close(0u32.into(), b"retry");
                        continue;
                    }

                    sh.hint.store(crate::proto::HINT_NONE, Ordering::SeqCst);
                    window::set_no_display(false);
                    sh.waiting.store(false, Ordering::SeqCst);
                    window::set_privacy_screen(false, String::new(), true);
                    let (info_tx, mut info_rx) = mpsc::unbounded_channel::<(u32, u32, String)>();
                    let new_clip = if !primary { None } else { match ClipSync::start_clip(&new_conn, plain_tx.clone(), false, false) {
                        Ok(c) => Some(c),
                        Err(e) => {
                            log!("clipboard sharing off: {e:#}");
                            None
                        }
                    }};
                    let new_uni = tokio::spawn(crate::uni_demux::accept_uni_loop(
                        new_conn.clone(),
                        new_clip.as_ref().map(Arc::downgrade),
                        primary.then(|| audio_tx.clone()),
                    ))
                    .abort_handle();
                    let (new_read, lock_keys, dpi) = spawn_ctrl_read(&rt_handle, sh.clone(), new_recv, new_clip, info_tx, route.public_pause_route(&new_conn), !view_only);
                    let first_video = rc_viewer::session::FirstVideo::default();
                    let start_video = || tokio::spawn(video_rx::run(new_conn.clone(), frames.clone(), first_video.received.clone(), plain_tx.clone(),
                        counters.clone(), (sim_loss > 0.0).then(|| crate::lossim::LossSim::new(sim_loss, sim_burst, now_us() ^ 0x9E37_79B9_7F4A_7C15)),
                        primary.then(|| audio_tx.clone())));
                    // In a privacy handoff do not let a candidate produce pixels before the host accepts the exact display.
                    let mut new_video = (!rescope).then(&start_video);
                    let info_deadline = Instant::now() + Duration::from_secs(10);
                    let ready = loop {
                        if sh.quit.load(Ordering::Relaxed) || wstate.closed.load(Ordering::Relaxed) {
                            new_read.abort();
                            if let Some(v) = &new_video { v.abort(); }
                            new_uni.abort();
                            new_conn.close(0u32.into(), b"bye");
                            return;
                        }
                        if !rescope && (sh.paused.load(Ordering::SeqCst) || is_blocking_hint(sh.hint.load(Ordering::SeqCst))) {
                            break true;
                        }
                        let rem = info_deadline.saturating_duration_since(Instant::now());
                        // While the host asks its user, its answer (a picture
                        // or a close code) ends the wait, not this timer:
                        // redialing would pop the question up again.
                        if rem.is_zero() && !sh.waiting.load(Ordering::SeqCst) {
                            break false;
                        }
                        tokio::select! {
                            r = info_rx.recv() => {
                                break r.is_some();
                            }
                            _ = new_conn.closed() => {
                                break false;
                            }
                            _ = tokio::time::sleep(if rem.is_zero() { Duration::from_millis(100) } else { rem.min(Duration::from_millis(100)) }) => {}
                        }
                    };
                    let scope_current = !rescope || crate::popout_link::next(bound_scope, &window::pinned_display().unwrap_or_default())
                        .is_some_and(|(v, _)| v == attempt_scope);
                    if ready && scope_current && new_conn.close_reason().is_none() {
                        if rescope {
                            bound_scope = attempt_scope;
                            popout_picture_wait(false);
                            frames.wake();
                        }
                        let running = new_video.take().unwrap_or_else(start_video);
                        reconnected = Some((new_conn, new_send, new_read, running, new_uni, lock_keys.load(Ordering::Acquire), dpi, first_video));
                        break;
                    }
                    new_read.abort();
                    if let Some(v) = new_video { v.abort(); let _ = v.await; }
                    new_uni.abort();
                    if let Some(reason) = check_terminal_refusal(&new_conn).await {
                        if rescope && park_refused_scope(&reason, attempt_scope, &mut bound_scope, &mut layout_retries) { continue; }
                        terminal_reason = Some(reason);
                        break;
                    }
                    new_conn.close(0u32.into(), b"retry");
                }

                if let Some(reason) = terminal_reason {
                    match reconnect_refusal_action(window::detached(), &reason, window::privacy_error().as_deref()) {
                        ReconnectRefusal::CloseImmediately(why) => {
                            log!("detached display closed/unavailable during reconnect ({reason}); closing window immediately");
                            status(&format!("closed\t{why}"));
                            window::close();
                        }
                        ReconnectRefusal::NotifyAndClose(why) => {
                            log!("reconnect refused ({reason}): {why}");
                            status(&format!("closed\t{why}"));
                            crate::toolbar::closed(&why);
                            tokio::time::sleep(CLOSED_NOTICE).await;
                            window::close();
                        }
                    }
                    return;
                }
                let Some((new_conn, new_send, new_read, new_video, new_uni, lock_keys, dpi, first_video)) = reconnected else {
                    if !sh.quit.load(Ordering::Relaxed) && !wstate.closed.load(Ordering::Relaxed) {
                        log!("reconnect timed out after {} s", REJOIN_FOR.as_secs());
                        status(&format!("closed\t{}", tr("重连超时", "Reconnect timed out")));
                        crate::toolbar::closed(tr("重连超时，连接已断开", "Reconnect timed out; disconnected"));
                        tokio::time::sleep(CLOSED_NOTICE).await;
                        window::close();
                    }
                    return;
                };

                let (k, addr, rtt) = net::selected_path(&new_conn);
                log!("reconnected via {} {addr} (rtt {rtt:.0} ms)", net::path_label(k));
                audio_reset.store(true, Ordering::Release);
                *sh.active_conn.lock().unwrap() = new_conn.clone();
                let _ = writer_tx.send(Some((new_send, lock_keys)));
                dpi.lock().unwrap().connected(&sh.ctrl);
                if window::privacy_allowed() && !window::detached() {
                    let _ = sh.ctrl.send(Msg::SetLockOnDisconnect {
                        on: crate::quality::lock_on_disconnect(),
                    });
                }
                window::game_mouse::connected(true);
                *sh.last_heard.lock().unwrap() = Instant::now();
                sh.silent.store(false, Ordering::SeqCst);
                sh.reconnecting.store(false, Ordering::SeqCst);
                sh.paused.report_connected(|line| {
                    status(line);
                    let done = match (handoff_wait, route.relay_only) {
                        (true, _) => tr("已重连", "Reconnected"),
                        (false, true) => tr("已切到只走中转", "Now relay only"),
                        (false, false) => tr("已切到自动线路", "Now on Auto route"),
                    };
                    crate::toolbar::update(crate::toolbar::Tone::Good, done.into(), vec![], false);
                });
                let new_watchdog = spawn_watchdog(&rt_handle, sh.clone(), new_conn.clone(), first_video);

                conn = new_conn;
                read_handle = new_read;
                video_handle = new_video;
                uni_handle = new_uni;
                watchdog_handle = new_watchdog;
            }
        });
    }
    if let Some(path) = a.script.clone() {
        let sh = sh.clone();
        rt.spawn(async move { script_loop(&sh, &path).await });
    }
    window::run_loop();
    sh.quit.store(true, Ordering::SeqCst);
    if let Some(gp) = sh.gamepad.lock().unwrap().take() {
        drop(gp);
    }
    frames.close();
    audio_stop.store(true, Ordering::SeqCst);
    let _ = ctrl_tx.send(Msg::ReleaseAll);
    let _ = render.join();
    if let Some(player) = audio_player { let _ = player.join(); }
    window::close_all_detached(Duration::from_millis(1500));
    let final_conn = sh.active_conn.lock().unwrap().clone();
    let final_ep = sh.active_ep.lock().unwrap().clone();
    rt.block_on(async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        final_conn.close(0u32.into(), b"bye");
        let _ = tokio::time::timeout(Duration::from_secs(2), final_ep.close()).await;
    });
    Ok(())
}

fn silent_text() -> &'static str {
    tr("对方没有回应，连接已断开", "Remote PC stopped responding; disconnected")
}

fn peer_close_text(code: u64, reason: &[u8]) -> String {
    if code == u64::from(crate::proto::CLOSE_DISPLAY_UNAVAILABLE) {
        if reason == crate::privacy::RESTORE_INCOMPLETE { return crate::privacy::restore_incomplete().into(); }
        if reason == crate::host::POPOUT_CAPTURE_UNAVAILABLE { return capture_unavailable_text().into(); }
        if reason == crate::host::POPOUT_CAPTURE_INTERRUPTED { return capture_interrupted_text().into(); }
    }
    if code == u64::from(crate::proto::CLOSE_CAPTURE_FAILED) {
        return rc_viewer::session::capture_failure_text(close_text(code as u32), reason);
    }
    close_text(code as u32).into()
}

/// Why the connection ended, for the window title; None when this side closed it.
fn why_closed(e: &iroh::endpoint::ConnectionError) -> Option<String> {
    use iroh::endpoint::ConnectionError;
    Some(match e {
        ConnectionError::LocallyClosed => return None,
        ConnectionError::ApplicationClosed(c) => peer_close_text(c.error_code.into_inner(), c.reason.as_ref()),
        ConnectionError::TimedOut => silent_text().into(),
        _ => tr("连接已断开", "Disconnected").into(),
    })
}

/// Why the host closed the connection, in words, if it did.
fn refusal(reason: ConnectionError, privacy_error: Option<&str>) -> Option<String> {
    Some(match reason {
        ConnectionError::LocallyClosed => return None,
        ConnectionError::ApplicationClosed(c) => {
            let code = c.error_code.into_inner();
            let why = peer_close_text(code, c.reason.as_ref());
            if code == u64::from(crate::proto::CLOSE_DISPLAY_UNAVAILABLE)
                && let Some(detail) = privacy_error.map(str::trim).filter(|s| !s.is_empty())
            {
                // The lobby reads one @status line; preserve that boundary.
                format!("{why}: {}", detail.replace(['\r', '\n', '\t'], " "))
            } else {
                why
            }
        }
        ConnectionError::TimedOut => silent_text().to_string(),
        e => format!("{}{e}", tr("连接断开：", "Disconnected: ")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_connect_keeps_an_early_pause_until_resume() {
        let paused = PauseStatus::default();
        let reader = paused.begin_reader();
        let mut lines = Vec::new();
        paused.set(reader, true, |line| {
            assert!(paused.load(Ordering::SeqCst));
            assert!(paused.reader.try_lock().is_err());
            lines.push(line);
        });
        paused.report_connected(|line| lines.push(line));
        paused.set(reader, false, |line| {
            assert!(!paused.load(Ordering::SeqCst));
            assert!(paused.reader.try_lock().is_err());
            lines.push(line);
        });
        assert_eq!(lines, ["paused", "resumed"]);
    }

    #[test]
    fn initial_connect_before_pause_reports_both_in_order() {
        let paused = PauseStatus::default();
        let reader = paused.begin_reader();
        let mut lines = Vec::new();
        paused.report_connected(|line| {
            assert!(paused.reader.try_lock().is_err());
            lines.push(line);
        });
        paused.set(reader, true, |line| lines.push(line));
        assert_eq!(lines, ["connected", "paused"]);
    }

    #[test]
    fn reconnect_only_reports_success_and_shows_banner_when_unpaused() {
        for on in [true, false] {
            let paused = PauseStatus::default();
            let old = paused.begin_reader();
            paused.set(old, true, |_| {});
            let reader = paused.begin_reader();
            let mut lines = Vec::new();
            if on {
                paused.set(reader, true, |line| lines.push(line));
            }
            // An aborted reader must not undo the new reader's pause or reset.
            paused.set(old, !on, |line| lines.push(line));
            let mut banner = false;
            paused.report_connected(|line| {
                lines.push(line);
                banner = true;
            });
            assert_eq!(lines, [if on { "paused" } else { "connected" }]);
            assert_eq!(banner, !on);
        }
    }

    fn app_close(code: u32) -> ConnectionError {
        ConnectionError::ApplicationClosed(iroh::endpoint::ApplicationClose {
            error_code: code.into(),
            reason: Default::default(),
        })
    }

    #[test]
    fn popout_privacy_transition_is_not_a_user_close_or_a_missing_display() {
        let reason = |code: u32, detail: &'static [u8]| ConnectionError::ApplicationClosed(iroh::endpoint::ApplicationClose {
            error_code: code.into(), reason: bytes::Bytes::from_static(detail)
        });
        assert!(privacy_rebind(&reason(crate::proto::CLOSE_DISPLAY_UNAVAILABLE, crate::host::POPOUT_REBIND)));
        assert!(!privacy_rebind(&reason(crate::proto::CLOSE_DISPLAY_UNAVAILABLE, b"detached display unavailable")));
        assert!(!privacy_rebind(&reason(net::CLOSE_DENIED, crate::host::POPOUT_REBIND)));
        let (mut bound, mut retry) = (4, (4, 0));
        let busy = reason(crate::proto::CLOSE_DISPLAY_UNAVAILABLE, crate::host::POPOUT_LAYOUT_BUSY);
        for expected in [4, 4, 5] {
            assert!(park_refused_scope(&busy, 5, &mut bound, &mut retry));
            assert_eq!(bound, expected);
        }
        assert!(!park_refused_scope(&reason(net::CLOSE_DENIED, b""), 6, &mut bound, &mut retry));
    }

    #[test]
    fn local_close_preserves_startup_error_and_peer_close_reports_its_reason() {
        let detail = Some("driver\nnot ready");
        let display = crate::proto::CLOSE_DISPLAY_UNAVAILABLE;
        assert_eq!(refusal(ConnectionError::LocallyClosed, detail), None);
        assert_eq!(refusal(app_close(net::CLOSE_DENIED), detail).as_deref(), Some(close_text(net::CLOSE_DENIED)));
        assert_eq!(refusal(ConnectionError::TimedOut, detail).as_deref(), Some(silent_text()));
        assert_eq!(refusal(app_close(display), None).as_deref(), Some(close_text(display)));
        let incomplete = ConnectionError::ApplicationClosed(iroh::endpoint::ApplicationClose {
            error_code: display.into(), reason: crate::privacy::RESTORE_INCOMPLETE.into(),
        });
        assert_eq!(why_closed(&incomplete).as_deref(), Some(crate::privacy::restore_incomplete()));
        assert_eq!(refusal(incomplete, None).as_deref(), Some(crate::privacy::restore_incomplete()));
        assert_eq!(refusal(app_close(display), detail), Some(format!("{}: driver not ready", close_text(display))));
    }

    #[test]
    fn private_capture_failures_are_distinct_and_terminal_even_during_rebind() {
        let display = crate::proto::CLOSE_DISPLAY_UNAVAILABLE;
        assert_ne!(capture_unavailable_text(), capture_interrupted_text());
        for (reason, text) in [
            (crate::host::POPOUT_CAPTURE_UNAVAILABLE, capture_unavailable_text()),
            (crate::host::POPOUT_CAPTURE_INTERRUPTED, capture_interrupted_text()),
        ] {
            let err = ConnectionError::ApplicationClosed(iroh::endpoint::ApplicationClose {
                error_code: display.into(), reason: reason.into(),
            });
            assert_eq!(why_closed(&err).as_deref(), Some(text));
            assert_eq!(refusal(err.clone(), None).as_deref(), Some(text));
            assert_ne!(peer_close_text(net::CLOSE_DENIED.into(), reason), text);
            assert_eq!(rejoin_for(&err, true), None);
            assert!(!privacy_rebind(&err));
            assert!(!park_refused_scope(&err, 5, &mut 4, &mut (4, 0)));
            assert_eq!(reconnect_refusal_action(true, &err, None), ReconnectRefusal::CloseImmediately(text.into()));
        }
    }

    #[test]
    fn issue11_capture_failure_ends_startup_live_and_reconnect() {
        let code = crate::proto::CLOSE_CAPTURE_FAILED;
        let err = ConnectionError::ApplicationClosed(iroh::endpoint::ApplicationClose {
            error_code: code.into(), reason: bytes::Bytes::from_static(b"first frame unavailable"),
        });
        let text = format!("{}: first frame unavailable", close_text(code));
        assert_eq!(rejoin_for(&err, true), None);
        assert_eq!(terminal_close_code(&err), Some(code));
        assert_eq!(why_closed(&err).as_ref(), Some(&text));
        assert_eq!(refusal(err.clone(), None).as_ref(), Some(&text));
        assert_eq!(reconnect_refusal_action(true, &err, None), ReconnectRefusal::NotifyAndClose(text));
    }

    #[test]
    fn rejoins_on_loss_and_handoff_but_not_on_the_hosts_reasons() {
        assert_eq!(rejoin_for(&ConnectionError::TimedOut, false), Some(Rejoin::Lost));
        assert_eq!(rejoin_for(&ConnectionError::Reset, false), Some(Rejoin::Lost));
        // The watchdog closes a silent connection itself.
        assert_eq!(rejoin_for(&ConnectionError::LocallyClosed, true), Some(Rejoin::Lost));
        assert_eq!(rejoin_for(&ConnectionError::LocallyClosed, false), None);
        assert_eq!(rejoin_for(&app_close(net::CLOSE_HANDOFF), false), Some(Rejoin::Handoff));
        for code in [
            net::CLOSE_DENIED,
            net::CLOSE_NOT_MET,
            net::CLOSE_BUSY,
            net::CLOSE_LOCKED,
            net::CLOSE_DISCONNECTED,
            net::CLOSE_STOPPED,
            net::CLOSE_SHUTDOWN,
            net::CLOSE_NO_ANSWER,
            0,
        ] {
            assert_eq!(rejoin_for(&app_close(code), false), None, "code {code}");
        }
        for code in [net::CLOSE_DENIED, net::CLOSE_BUSY, net::CLOSE_LOCKED, net::CLOSE_NO_ANSWER] {
            assert_eq!(terminal_close_code(&app_close(code)), Some(code));
        }
        assert_eq!(terminal_close_code(&app_close(net::CLOSE_HANDOFF)), None);
    }

    #[test]
    fn rejoin_backoff_is_short_and_bounded() {
        let ms: Vec<u128> = (1..=6).map(|t| rejoin_backoff(t).as_millis()).collect();
        assert_eq!(ms, [500, 1000, 2000, 2000, 2000, 2000]);
        assert_eq!(rejoin_backoff(u32::MAX), Duration::from_secs(2));
        assert!(REJOIN_FOR >= Duration::from_secs(30) && REJOIN_FOR <= Duration::from_secs(60));
    }

    #[test]
    fn reconnect_refusal_preserves_restore_incomplete_privacy_error_and_detached_fast_exit() {
        let display = crate::proto::CLOSE_DISPLAY_UNAVAILABLE;
        let incomplete = ConnectionError::ApplicationClosed(iroh::endpoint::ApplicationClose {
            error_code: display.into(),
            reason: crate::privacy::RESTORE_INCOMPLETE.into(),
        });
        assert_eq!(
            reconnect_refusal_action(false, &incomplete, None),
            ReconnectRefusal::NotifyAndClose(crate::privacy::restore_incomplete().to_owned())
        );
        assert_eq!(
            reconnect_refusal_action(false, &app_close(display), Some("driver\nnot ready")),
            ReconnectRefusal::NotifyAndClose(format!("{}: driver not ready", close_text(display)))
        );
        assert_eq!(
            reconnect_refusal_action(true, &app_close(display), None),
            ReconnectRefusal::CloseImmediately(close_text(display).to_owned())
        );
        assert_eq!(
            reconnect_refusal_action(true, &app_close(net::CLOSE_DENIED), None),
            ReconnectRefusal::NotifyAndClose(close_text(net::CLOSE_DENIED).to_owned())
        );
    }
}

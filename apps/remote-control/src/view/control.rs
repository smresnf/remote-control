use super::*;
use super::connection::watch_public_pause;
use super::stats::hint_text;
pub(super) use rc_viewer::control::encode_stamped_batch;

/// Whether the display a window was pinned to is still one of the host's.
fn still_there(list: &[crate::proto::MonitorDesc], pinned: &str) -> bool {
    list.iter().any(|m| m.id == pinned)
}

// Monitors may arrive before this attempt is selected as the control writer.
pub(super) struct DpiRestore {
    device: Option<String>,
    seen: HashSet<String>,
    early: Option<Vec<MonitorDesc>>,
}

impl DpiRestore {
    fn first_reports<'a>(&mut self, list: &'a [MonitorDesc]) -> Vec<&'a MonitorDesc> {
        if self.device.is_none() { return Vec::new(); }
        if let Some(early) = &mut self.early {
            list.clone_into(early);
            return Vec::new();
        }
        list.iter().filter(|m| m.dpi_percent != 0 && !m.id.is_empty()
            && !self.seen.contains(&m.id) && self.seen.insert(m.id.clone())).collect()
    }

    fn observe(&mut self, list: &[MonitorDesc], ctrl: &CtrlTx) {
        let new = self.first_reports(list);
        if new.is_empty() { return; }
        // Another window can change or clear a preference before this screen appears.
        let pref = crate::quality::vdisp_pref(self.device.as_deref().unwrap());
        if !pref.remember_monitor_dpi { return; }
        for m in new {
            if let Some(&dpi) = pref.monitor_dpi.get(&m.id)
                && dpi != m.dpi_percent && window::supports_dpi(m, dpi)
            {
                let _ = ctrl.send(Msg::SetMonitorDpi { monitor_id: m.id.clone(), dpi_percent: dpi });
            }
        }
    }

    pub(super) fn connected(&mut self, ctrl: &CtrlTx) {
        if let Some(early) = self.early.take() { self.observe(&early, ctrl); }
    }
}

pub(super) fn spawn_ctrl_read(
    rt: &tokio::runtime::Handle,
    sh: Arc<Shared>,
    mut recv: RecvStream,
    clip: Option<Arc<ClipSync>>,
    info_tx: mpsc::UnboundedSender<(u32, u32, String)>,
    pause_route: Option<(Endpoint, Connection)>,
    input: bool,
) -> (AbortHandle, Arc<AtomicBool>, Arc<Mutex<DpiRestore>>) {
    let device = input.then(crate::quality::current_device_id).flatten();
    let dpi = Arc::new(Mutex::new(DpiRestore { device, seen: HashSet::new(), early: Some(Vec::new()) }));
    let reader_dpi = dpi.clone();
    // The ack must belong to this exact reader, never a failed/replaced attempt.
    let lock_keys = Arc::new(AtomicBool::new(false));
    let ack = lock_keys.clone();
    let mouse_stream = window::game_mouse::begin_hint_stream();
    let reader = sh.paused.begin_reader();
    let notify_pause = pause_route.map(|(ep, conn)| {
        let (tx, rx) = tokio::sync::watch::channel((false, 0));
        rt.spawn(watch_public_pause(ep, conn, rx));
        tx
    });
    let task = rt.spawn(async move {
        let mut missing_pin = None;
        while let Ok(m) = read_msg(&mut recv).await {
            *sh.last_heard.lock().unwrap() = Instant::now();
            // A reopened capture can have the same size on another desktop.
            // Only visible host-local positions are moves; hiding the overlay
            // in response to our own input must not defeat click deduplication.
            #[cfg(windows)]
            if matches!(m, Msg::Info { .. } | Msg::Desktop { .. } | Msg::CursorPos { visible: true, .. }) {
                window::invalidate_absolute_position();
            }
            match m {
                Msg::LockKeysReady => ack.store(true, Ordering::Release),
                Msg::Info { width, height, encoder, streaming: s } => {
                    HOST_POPOUTS.store(s.detached_display_supported, Ordering::Release);
                    HOST_PRIVATE_SWITCH.store(s.private_primary_switch, Ordering::Release);
                    log!(
                        "host streams {width}x{height} at up to {} fps and {:.1} Mbps, {}",
                        s.fps,
                        s.max_kbps as f64 / 1000.0,
                        if s.yuv444 { "4:4:4" } else if s.can444 { "4:2:0 (4:4:4 on offer)" } else { "4:2:0" }
                    );
                    crate::quality::set_streaming((width as u32, height as u32), s);
                    let _ = info_tx.send((width as u32, height as u32, encoder));
                }
                Msg::Stats(s) => *sh.host.lock().unwrap() = Some(s),
                Msg::Waiting => {
                    sh.waiting.store(true, Ordering::SeqCst);
                    log!("the host asks its user");
                    status("waiting");
                }
                Msg::Paused { on } => {
                    if let Some(tx) = &notify_pause {
                        tx.send_if_modified(|(old, n)| {
                            if *old == on { return false; }
                            *old = on;
                            if on { *n = n.wrapping_add(1); }
                            true
                        });
                    }
                    sh.paused.set(reader, on, |line| {
                        log!("picture {}", if on { "paused by the host: only a public relay between us" } else { "goes on" });
                        status(line);
                    });
                }
                Msg::Hint { what } if what == crate::proto::HINT_NO_SAS => {
                    log!("the host could not press Ctrl+Alt+Del (no service there)");
                    *sh.no_sas.lock().unwrap() = Some(Instant::now());
                }
                Msg::Hint { what } => {
                    log!("host hint: {}", hint_text(what).map_or("picture back", |t| t.0));
                    sh.hint.store(what, Ordering::SeqCst);
                    window::set_no_display(what == crate::proto::HINT_NO_DISPLAY);
                }
                Msg::Pong { t_us } => {
                    sh.input_rtt.lock().unwrap().push(now_us().saturating_sub(t_us) as f64 / 1000.0)
                }
                Msg::ProbeReply { x, y } => sh.probe.lock().unwrap().push((x, y)),
                Msg::Desktop { name } => log!("host desktop: {name}"),
                Msg::Monitors { list, current } => {
                    // Legacy hosts can still send a transitional roster. Ignore it
                    // before changing the menu, saving preferences, or closing a pop-out.
                    // A Mac's privacy screen covers its real displays, so its list stays real.
                    if !crate::monitors::roster_allowed(window::privacy_screen() && !crate::quality::host_mac(), &list) { continue; }
                    let names: Vec<String> = list
                        .iter()
                        .map(|m| format!("{} {}x{} at ({}, {})", m.name, m.width, m.height, m.x, m.y))
                        .collect();
                    log!("host displays: {} (streaming {})", names.join("; "), current as u32 + 1);
                    match window::pinned_display() {
                        Some(pin) if !still_there(&list, &pin) => {
                            #[cfg(windows)]
                            window::invalidate_absolute_position();
                            // Only the host can distinguish a temporary topology change from deletion.
                            if missing_pin.is_none() && POPOUT_PICTURE_EPOCH.load(Ordering::Acquire) & 1 == 0 {
                                popout_picture_wait(true);
                                missing_pin = Some(POPOUT_PICTURE_EPOCH.load(Ordering::Acquire));
                            }
                            log!("display {pin} is unavailable; waiting for the host to rebind or close");
                            toolbar::update(toolbar::Tone::Fair,
                                tr("窗口已暂停，等待此屏可用", "Window paused until this display is available").into(), vec![], true);
                        }
                        pin => {
                            if pin.as_deref().is_some_and(|id| list.get(current as usize).is_some_and(|m| m.id == id))
                                && !sh.reconnecting.load(Ordering::Acquire)
                                && missing_pin.take() == Some(POPOUT_PICTURE_EPOCH.load(Ordering::Acquire))
                            {
                                #[cfg(windows)]
                                window::invalidate_absolute_position();
                                popout_picture_wait(false);
                            }
                            reader_dpi.lock().unwrap().observe(&list, &sh.ctrl);
                            window::set_monitors(current as usize, &list);
                        }
                    }
                    publish_popout_scope(false);
                }
                m @ (Msg::CursorShape { .. } | Msg::CursorUse { .. } | Msg::CursorHidden) => window::remote_cursor(m),
                Msg::CursorPos { visible, x, y } => {
                    window::set_host_cursor(if visible { Some((x, y)) } else { None });
                }
                Msg::RelativeMouse { active } => {
                    window::game_mouse::remote_hint(mouse_stream, active);
                }
                Msg::VirtualDisplayDriverStatus { status, error } => {
                    window::set_vdriver_status(status, error);
                }
                Msg::GamepadRumble { slot, large_motor, small_motor } => {
                    if let Some(gp) = sh.gamepad.lock().unwrap().as_ref() {
                        gp.rumble(slot, large_motor, small_motor);
                    }
                }
                Msg::GamepadDriverStatus { status, error } => {
                    sh.gamepad_ready.store(true, Ordering::Release);
                    match status {
                        crate::proto::GDRIVER_NOT_INSTALLED => {
                            log!("gamepad: host ViGEmBus driver not installed ({error})");
                        }
                        crate::proto::GDRIVER_INSTALLING => {
                            log!("gamepad: host is installing ViGEmBus driver");
                        }
                        crate::proto::GDRIVER_INSTALLED => {
                            log!("gamepad: host ViGEmBus driver installed and ready");
                        }
                        crate::proto::GDRIVER_FAILED => {
                            log!("gamepad: host ViGEmBus driver install failed: {error}");
                        }
                        other => {
                            log!("gamepad: host driver status {other}: {error}");
                        }
                    }
                }
                Msg::VirtualDisplayError { message } => {
                    log!("virtual display error: {message}");
                    window::set_vdisplay_error(message);
                }
                Msg::VdisplayMemory(event) if !window::detached() => {
                    window::on_vdisplay_memory(event);
                }
                Msg::PrivatePopout { grant, primary } if !window::detached() && window::privacy_screen() => {
                    *PARENT_GRANT.lock().unwrap() = Some((grant, primary));
                    publish_popout_scope(true);
                    toolbar::refresh();
                }
                Msg::PrivacyScreenState { on, error, allowed } => {
                    if !on { clear_private_popout(); }
                    if !error.is_empty() {
                        log!("privacy screen error: {error}");
                    } else {
                        log!("privacy screen: {} (allowed={allowed})", if on { "on" } else { "off" });
                    }
                    window::set_privacy_screen(on, error, allowed);
                    publish_popout_scope(true);
                    if allowed && !window::detached() {
                        let _ = sh.ctrl.send(Msg::SetLockOnDisconnect {
                            on: crate::quality::lock_on_disconnect(),
                        });
                    }
                }
                Msg::ClipOffer { seq, .. } => {
                    if let Some(c) = &clip {
                        c.on_offer(seq);
                    }
                }
                Msg::HostAudioState { volume, muted } if !window::detached() => {
                    crate::audio::config::on_host_audio_state(volume, muted);
                }
                Msg::Windows { list } => {
                    window::set_remote_windows(list);
                }
                _ => {}
            }
        }
    })
    .abort_handle();
    (task, lock_keys, dpi)
}

pub(super) fn spawn_watchdog(
    rt: &tokio::runtime::Handle, sh: Arc<Shared>, conn: Connection, mut first: rc_viewer::session::FirstVideo,
) -> AbortHandle {
    rt.spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        loop {
            tick.tick().await;
            if conn.close_reason().is_some() || sh.quit.load(Ordering::Relaxed) { break; }
            let quiet = sh.last_heard.lock().unwrap().elapsed();
            if quiet >= HOST_SILENT {
                log!("nothing from the host for {:.1} s: closing", quiet.as_secs_f64());
                sh.silent.store(true, Ordering::SeqCst);
                conn.close(0u32.into(), b"host silent");
                break;
            }
            let now = tokio::time::Instant::now();
            // This watchdog starts only after admission; Waiting can precede a late Info.
            let paused = sh.paused.load(Ordering::SeqCst) || POPOUT_PICTURE_EPOCH.load(Ordering::Acquire) & 1 != 0;
            if first.deadline(paused, sh.hint.load(Ordering::SeqCst), now).is_some_and(|due| now >= due) {
                let why = tr("已连接，但 10 秒内未收到完整视频帧", "Connected, but no complete video frame arrived in 10s");
                conn.close(0u32.into(), b"no first video frame");
                status(&format!("closed\t{why}"));
                crate::toolbar::closed(why);
                tokio::time::sleep(CLOSED_NOTICE).await;
                window::close();
                break;
            }
        }
    })
    .abort_handle()
}

/// The host answers the pings every 200 ms; this long without a word, it is
/// gone. Home WiFi stalls for up to about 1 s (phase 0, P1-1), so 6 s is
/// several stalls back to back. QUIC's idle timeout is longer
/// (`net::IDLE_TIMEOUT`) and comes later still for a killed host: noq restarts
/// the idle timer when a packet goes out on a path that heard something since
/// its last send, and iroh keeps trying paths.
const HOST_SILENT: Duration = Duration::from_secs(6);

/// Coalesces consecutive `Msg::MouseMove` entries in a queued control batch to
/// the latest pointer coordinate (and its enqueue timestamp) while preserving
/// strict ordering around clicks, keys, wheels, and every other control message.
pub(super) fn coalesce_ctrl(batch: &mut Vec<StampedMsg>) {
    if batch.len() <= 1 {
        return;
    }
    let mut write = 0usize;
    for read in 0..batch.len() {
        let is_move = matches!(batch[read].msg, Msg::MouseMove { .. });
        if is_move && write > 0 && matches!(batch[write - 1].msg, Msg::MouseMove { .. }) {
            batch.swap(write - 1, read);
        } else {
            if write != read {
                batch.swap(write, read);
            }
            write += 1;
        }
    }
    batch.truncate(write);
}

/// Drains `ctrl_rx` on stream reconnect, dropping any stale queued input events
/// while keeping non-input control messages in order.
pub(super) fn drain_stale_inputs_for_reconnect(
    ctrl_rx: &mut mpsc::UnboundedReceiver<StampedMsg>,
    kept: &mut Vec<StampedMsg>,
) {
    kept.clear();
    while let Ok(item) = ctrl_rx.try_recv() {
        if item.tick_ms.is_none() && !is_input_msg(&item.msg) {
            kept.push(item);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_wire(mut buf: &[u8]) -> Vec<Msg> {
        let mut out = Vec::new();
        while !buf.is_empty() {
            let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
            out.push(Msg::decode(&buf[4..4 + len]).unwrap());
            buf = &buf[4 + len..];
        }
        out
    }

    #[test]
    fn monitor_dpi_applies_once_after_writer_selection_and_on_hotplug() {
        let mut restore = DpiRestore { device: Some("host".into()), seen: HashSet::new(), early: Some(Vec::new()) };
        let mon = |id: &str, dpi| MonitorDesc {
            id: id.into(), dpi_percent: dpi, dpi_min_percent: 100, dpi_max_percent: 300, ..Default::default()
        };
        assert!(restore.first_reports(&[mon("a", 150)]).is_empty());
        let early = restore.early.take().unwrap();
        assert_eq!(restore.first_reports(&early)[0].id, "a");
        assert!(restore.first_reports(&[mon("a", 125), mon("b", 0)]).is_empty());
        assert_eq!(restore.first_reports(&[mon("a", 150), mon("b", 100)])[0].id, "b");
        restore.device = None;
        assert!(restore.first_reports(&[mon("c", 100)]).is_empty());
    }

    #[test]
    fn a_pinned_window_closes_only_when_its_display_is_gone() {
        let mon = |id: &str| crate::proto::MonitorDesc {
            name: id.into(),
            id: id.into(),
            width: 1920,
            height: 1080,
            hz: 60,
            is_virtual: true,
            slot: 1,
            ..Default::default()
        };
        assert!(still_there(&[mon("\\.\\DISPLAY1"), mon("virt-1")], "virt-1"));
        assert!(!still_there(&[mon("\\.\\DISPLAY1")], "virt-1"));
        assert!(!still_there(&[], "virt-1"));
    }

    #[test]
    fn coalesce_ctrl_preserves_repeated_game_turns_before_wire_conversion() {
        let mut batch: Vec<_> = (0..24).map(|i| StampedMsg {
            msg: Msg::MouseDelta { dx: 24, dy: -1 }, tick_ms: Some(i),
        }).collect();
        coalesce_ctrl(&mut batch);
        assert_eq!(batch.len(), 24);
        for (i, item) in batch.iter().enumerate() {
            assert_eq!(item.tick_ms, Some(i as u32));
            assert_eq!(item.msg, Msg::MouseDelta { dx: 24, dy: -1 });
        }
    }

    #[test]
    fn coalesce_ctrl_merges_adjacent_mouse_moves_and_keeps_latest_tick() {
        let mut batch = vec![
            StampedMsg { msg: Msg::MouseMove { x: 10, y: 10 }, tick_ms: Some(100) },
            StampedMsg { msg: Msg::MouseMove { x: 20, y: 20 }, tick_ms: Some(105) },
            StampedMsg { msg: Msg::MouseMove { x: 30, y: 30 }, tick_ms: Some(112) },
            StampedMsg { msg: Msg::MouseButton { button: 0, down: true }, tick_ms: Some(115) },
            StampedMsg { msg: Msg::MouseMove { x: 40, y: 40 }, tick_ms: Some(200) },
            StampedMsg { msg: Msg::MouseMove { x: 50, y: 50 }, tick_ms: Some(240) },
            StampedMsg { msg: Msg::MouseButton { button: 0, down: false }, tick_ms: Some(245) },
            StampedMsg { msg: Msg::MouseMove { x: 60, y: 60 }, tick_ms: Some(300) },
        ];
        coalesce_ctrl(&mut batch);
        assert_eq!(batch.len(), 5);
        assert!(matches!(batch[0].msg, Msg::MouseMove { x: 30, y: 30 }));
        assert_eq!(batch[0].tick_ms, Some(112));
        assert!(matches!(batch[1].msg, Msg::MouseButton { button: 0, down: true }));
        assert_eq!(batch[1].tick_ms, Some(115));
        assert!(matches!(batch[2].msg, Msg::MouseMove { x: 50, y: 50 }));
        assert_eq!(batch[2].tick_ms, Some(240));
        assert!(matches!(batch[3].msg, Msg::MouseButton { button: 0, down: false }));
        assert_eq!(batch[3].tick_ms, Some(245));
        assert!(matches!(batch[4].msg, Msg::MouseMove { x: 60, y: 60 }));
        assert_eq!(batch[4].tick_ms, Some(300));
    }

    #[test]
    fn stamped_mouse_frames_match_wire_golden_and_owned_encoding() {
        for (ms, x, y) in [(0, 0, u16::MAX), (u32::MAX, u16::MAX, 0), (0x1020_3040, 0x1234, 0xabcd)] {
            let mut wire = vec![0xfe, 0xed]; // Existing bytes must not be overwritten by a length prefix.
            encode_stamped_batch(&mut wire, [
                StampedMsg { msg: Msg::MouseMove { x, y }, tick_ms: Some(ms) },
                StampedMsg { msg: Msg::MouseButton { button: 1, down: false }, tick_ms: Some(ms) },
            ]);
            let [a, b, c, d] = ms.to_be_bytes();
            let [e, f] = x.to_be_bytes();
            let [g, h] = y.to_be_bytes();
            assert_eq!(wire, [0xfe, 0xed, 0, 0, 0, 5, 18, a, b, c, d,
                              0, 0, 0, 5, 2, e, f, g, h, 0, 0, 0, 3, 3, 1, 0]);
            let mut owned = vec![0xfe, 0xed];
            for msg in [Msg::InputTick { ms }, Msg::MouseMove { x, y }, Msg::MouseButton { button: 1, down: false }] {
                owned.extend_from_slice(&msg.encode());
            }
            assert_eq!(wire, owned);
        }
    }

    #[test]
    fn encode_stamped_batch_emits_ticks_on_change_and_throttle_only() {
        // Mixed-timestamp batch emits two InputTicks (one per distinct tick).
        let mut wire = Vec::new();
        encode_stamped_batch(
            &mut wire,
            vec![
                StampedMsg { msg: Msg::Key { scan: 0x1E, down: true }, tick_ms: Some(1000) },
                StampedMsg { msg: Msg::Key { scan: 0x30, down: true }, tick_ms: Some(3950) },
            ],
        );
        assert_eq!(
            decode_wire(&wire),
            vec![
                Msg::InputTick { ms: 1000 },
                Msg::Key { scan: 0x1E, down: true },
                Msg::InputTick { ms: 3950 },
                Msg::Key { scan: 0x30, down: true },
            ]
        );

        // Same-timestamp consecutive inputs emit only one InputTick.
        wire.clear();
        encode_stamped_batch(
            &mut wire,
            vec![
                StampedMsg { msg: Msg::Key { scan: 0x1E, down: true }, tick_ms: Some(1000) },
                StampedMsg { msg: Msg::Key { scan: 0x30, down: true }, tick_ms: Some(1000) },
            ],
        );
        assert_eq!(
            decode_wire(&wire),
            vec![
                Msg::InputTick { ms: 1000 },
                Msg::Key { scan: 0x1E, down: true },
                Msg::Key { scan: 0x30, down: true },
            ]
        );

        // Throttle resets InputTick tracking so a following input re-emits its tick.
        wire.clear();
        encode_stamped_batch(
            &mut wire,
            vec![
                StampedMsg { msg: Msg::Key { scan: 0x1E, down: true }, tick_ms: Some(1000) },
                StampedMsg::plain(Msg::Throttle { fps: 0 }),
                StampedMsg { msg: Msg::Key { scan: 0x30, down: true }, tick_ms: Some(1000) },
            ],
        );
        assert_eq!(
            decode_wire(&wire),
            vec![
                Msg::InputTick { ms: 1000 },
                Msg::Key { scan: 0x1E, down: true },
                Msg::Throttle { fps: 0 },
                Msg::InputTick { ms: 1000 },
                Msg::Key { scan: 0x30, down: true },
            ]
        );

        // Non-input batch emits no InputTick.
        wire.clear();
        encode_stamped_batch(
            &mut wire,
            vec![
                StampedMsg::plain(Msg::Ping { t_us: 42 }),
                StampedMsg::plain(Msg::RequestKeyframe),
            ],
        );
        assert_eq!(decode_wire(&wire), vec![Msg::Ping { t_us: 42 }, Msg::RequestKeyframe]);
    }

    #[test]
    fn ctrl_tx_stamps_only_input_and_reconnect_drain_drops_stale_inputs() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let ctrl = CtrlTx::new(tx, Instant::now());
        ctrl.send(Msg::MouseMove { x: 1, y: 2 }).unwrap();
        ctrl.send(Msg::Throttle { fps: 5 }).unwrap();
        ctrl.send(Msg::MouseButton { button: 0, down: true }).unwrap();
        ctrl.send(Msg::Key { scan: 0x1E, down: true }).unwrap();
        ctrl.send(Msg::LockKeys { mask: 2 }).unwrap();
        ctrl.send(Msg::RequestKeyframe).unwrap();
        ctrl.send(Msg::Wheel { delta: 120, horizontal: false }).unwrap();
        ctrl.send(Msg::ReleaseAll).unwrap();

        let mut kept = Vec::new();
        drain_stale_inputs_for_reconnect(&mut rx, &mut kept);
        let msgs: Vec<Msg> = kept.into_iter().map(|s| {
            assert_eq!(s.tick_ms, None);
            s.msg
        }).collect();
        assert_eq!(msgs, vec![Msg::Throttle { fps: 5 }, Msg::RequestKeyframe, Msg::ReleaseAll]);

        // Verify stamping directly on a fresh send.
        ctrl.send(Msg::Key { scan: 0x20, down: false }).unwrap();
        let item = rx.try_recv().unwrap();
        assert!(item.tick_ms.is_some());
        assert_eq!(item.msg, Msg::Key { scan: 0x20, down: false });
    }
}

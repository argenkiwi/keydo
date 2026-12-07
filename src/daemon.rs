//! Main daemon loop — scans input devices, dispatches key events through keyboard state machines,
//! and services IPC connections (bind, macro, reload, layer-listen).

use crate::config::*;
use crate::config_impl::{config_add_entry, config_check_match, config_parse};
use crate::ipc::{IpcMessage, IpcMessageType, IpcServer, IpcStream};
use crate::keyboard_types::*;
use crate::keys::{KEYCODE_TABLE, KEYD_BACKSPACE, KEYD_ENTER, KEYD_ESC, KEYD_LEFTSHIFT, KEYD_SPACE, KEYD_TAB};

// ── Panic sequence detector ────────────────────────────────────────────────

struct PanicState { enter: bool, backspace: bool, escape: bool }

impl PanicState {
    fn new() -> Self { Self { enter: false, backspace: false, escape: false } }

    fn check(&mut self, code: u8, pressed: bool) {
        match code {
            c if c == KEYD_ENTER     => self.enter     = pressed,
            c if c == KEYD_BACKSPACE => self.backspace  = pressed,
            c if c == KEYD_ESC       => self.escape     = pressed,
            _ => {}
        }
        if self.enter && self.backspace && self.escape {
            eprintln!("Panic sequence detected — exiting.");
            std::process::exit(1);
        }
    }
}
use crate::device::*;
use crate::vkbd::Vkbd;

/// SCHED_FIFO priority for the daemon loop — high enough to preempt most user tasks.
#[cfg(target_os = "linux")]
const REALTIME_SCHED_PRIORITY: libc::c_int = 49;

/// Milliseconds since the first call, on a monotonic clock shared by the
/// daemon loop and the input backends (the macOS tap stamps events with it).
pub(crate) fn current_time_ms() -> i64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as i64
}

/// Rate-limited warning for input events that reach the daemon late, so
/// residual lag can be told apart from lag elsewhere (WindowServer, the app).
#[cfg(unix)]
#[derive(Default)]
struct LateEventLog {
    /// Late events since the last warning, and the worst delay among them.
    count: u32,
    worst_ms: i64,
    last_warn_ms: i64,
}

#[cfg(unix)]
impl LateEventLog {
    fn note(&mut self, delay_ms: i64) {
        if delay_ms < LATE_EVENT_WARN_MS { return; }
        self.count += 1;
        self.worst_ms = self.worst_ms.max(delay_ms);
        let now = current_time_ms();
        if now - self.last_warn_ms >= 1000 {
            log::warn!(
                "{} input event(s) reached the daemon late (worst {} ms)",
                self.count, self.worst_ms,
            );
            *self = LateEventLog { last_warn_ms: now, ..Default::default() };
        }
    }
}

fn caps_to_id_flags(caps: u8) -> u8 {
    let mut flags: u8 = 0;
    if caps & CAP_KEY != 0       { flags |= ID_KEY; }
    if caps & CAP_KEYBOARD != 0  { flags |= ID_KEYBOARD; }
    if caps & CAP_MOUSE_ABS != 0 { flags |= ID_TRACKPAD; }
    if caps & CAP_MOUSE != 0     { flags |= ID_MOUSE; }
    flags
}

fn manage_device(keyboards: &[Keyboard], device: &mut Device) -> Option<usize> {
    if device.is_virtual { return None; }
    let flags = caps_to_id_flags(device.capabilities);
    let mut best_idx: Option<usize> = None;
    let mut best_rank: i32 = 0;
    for (i, kbd) in keyboards.iter().enumerate() {
        let r = config_check_match(&kbd.config, &device.id, flags);
        if r > best_rank { best_rank = r; best_idx = Some(i); }
    }
    if best_rank == 1 && !((flags & ID_KEYBOARD != 0) && (flags & ID_TRACKPAD == 0)) {
        best_idx = None;
    }
    if best_idx.is_some() {
        if device.grab().is_err() {
            log::warn!("Failed to grab {}", device.path);
            return None;
        }
        log::info!("DEVICE: match    {}  ({})", device.id, device.name);
    } else {
        let _ = device.ungrab();
        log::info!("DEVICE: ignoring {}  ({})", device.id, device.name);
    }
    best_idx
}

/// Reap any exited children without blocking.
///
/// `Op::Command` spawns `/bin/sh` and drops the `Child` without waiting, so
/// without this every `command(...)` keypress would leave a zombie. This is
/// deliberately local rather than setting SIGCHLD to SIG_IGN: an ignored
/// SIGCHLD makes std's own `waitpid` on a failed exec return ECHILD (which it
/// asserts against, panicking the daemon), and resetting it in the child needs
/// `pre_exec`, which forces a full fork instead of posix_spawn. One cheap
/// syscall per loop iteration; returns immediately with ECHILD when idle.
#[cfg(unix)]
fn reap_children() {
    // SAFETY: waitpid with a null status pointer and WNOHANG has no
    // memory-safety requirements and never blocks.
    while unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } > 0 {}
}

// ── LED helpers (Linux only)───────────────────────────────────────────────

/// Write one EV_LED event directly to an fd (used for layer_indicator and LED forwarding).
#[cfg(target_os = "linux")]
fn write_led_fd(fd: RawFd, led: u8, state: bool) {
    #[repr(C)]
    struct Ev { time: libc::timeval, type_: u16, code: u16, value: i32 }
    // SAFETY: libc::timeval contains only integer fields and is valid when zero-initialized.
    let ev = Ev { time: unsafe { std::mem::zeroed() }, type_: 0x11, code: led as u16, value: state as i32 };
    // SAFETY: fd is a valid open device fd; pointer and size exactly match the Ev layout.
    unsafe { libc::write(fd, &ev as *const _ as *const libc::c_void, std::mem::size_of::<Ev>()); }
}

// ── Input text (for IPC_INPUT) ─────────────────────────────────────────────

fn input_text(vkbd: &Vkbd, text: &str, delay_us: u32) {
    // A table entry names this character iff it is exactly that one char —
    // compared directly so the scan below doesn't allocate a String per char.
    let names = |entry: Option<&'static str>, c: char| {
        entry.is_some_and(|n| n.chars().eq(std::iter::once(c)))
    };

    for c in text.chars() {
        let mut found = false;

        for (i, ent) in KEYCODE_TABLE.iter().enumerate() {
            if names(ent.name, c) {
                vkbd.send_key(i as u8, 1);
                vkbd.send_key(i as u8, 0);
                found = true;
                break;
            }
            if names(ent.shifted_name, c) {
                vkbd.send_key(KEYD_LEFTSHIFT, 1);
                vkbd.send_key(i as u8, 1);
                vkbd.send_key(i as u8, 0);
                vkbd.send_key(KEYD_LEFTSHIFT, 0);
                found = true;
                break;
            }
        }

        if !found {
            match c {
                ' '  => { vkbd.send_key(KEYD_SPACE, 1); vkbd.send_key(KEYD_SPACE, 0); found = true; }
                '\n' => { vkbd.send_key(KEYD_ENTER, 1); vkbd.send_key(KEYD_ENTER, 0); found = true; }
                '\t' => { vkbd.send_key(KEYD_TAB, 1);   vkbd.send_key(KEYD_TAB, 0);   found = true; }
                _ => {}
            }
        }

        if let Some(idx) = (!found).then(|| crate::unicode::unicode_lookup_index(c as u32)).flatten() {
            let codes = crate::unicode::unicode_get_sequence(idx);
            for &code in &codes {
                if code != 0 { vkbd.send_key(code, 1); vkbd.send_key(code, 0); }
            }
        }

        if delay_us > 0 {
            std::thread::sleep(std::time::Duration::from_micros(delay_us as u64));
        }
    }
}

// ── Output state ───────────────────────────────────────────────────────────

struct OutputState {
    vkbd:      Vkbd,
    keystate:  [u8; 256],
    listeners: Vec<IpcStream>,
    /// Scratch buffer for layer-listener messages, reused so a layer change
    /// with listeners attached doesn't allocate.
    msg_buf:   Vec<u8>,
}

/// Daemon-side runtime state kept per loaded keyboard, index-aligned with
/// `Daemon::keyboards`.
#[derive(Clone, Copy)]
struct KbdRuntime {
    /// Absolute time (ms, `current_time_ms` clock) of this keyboard's next
    /// pending engine timeout, or -1 if none. Lets the loop tick only the
    /// keyboards that are actually due.
    deadline: i64,
    /// Time of the last event fed to this keyboard. Event times come from the
    /// input backend and can trail a tick already delivered; they are clamped
    /// to this so the engine never sees time run backwards.
    last_time: i64,
}

impl KbdRuntime {
    const IDLE: Self = Self { deadline: -1, last_time: 0 };
}

/// An input event delivered to the daemon this many ms after the backend saw
/// it is logged as late (the daemon thread was starved).
#[cfg(unix)]
const LATE_EVENT_WARN_MS: i64 = 30;

// ── Daemon ─────────────────────────────────────────────────────────────────

pub struct Daemon {
    output:     OutputState,
    pub keyboards:   Vec<Keyboard>,
    pub devices:     Vec<Device>,
    pub device_kbd:  Vec<Option<usize>>,
    kbd_rt:     Vec<KbdRuntime>,
    ipc_server: Option<IpcServer>,
    config_dir: String,
    /// Scratch buffer for `dispatch_kbd`, reused across events so the hot path
    /// stays allocation-free. Only ever populated on Linux with layer_indicator
    /// enabled — see `DaemonOutput::on_layer_change`.
    grabbed_fds: Vec<RawFd>,
}

/// Parse every `.conf` file in `dir`, in sorted path order so startup and
/// `reload` always produce the same keyboard order (which decides
/// device-match ties in `manage_device`).
fn parse_config_dir(dir: &str) -> Vec<Keyboard> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut paths: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "conf"))
        .collect();
    paths.sort();
    paths.iter()
        .filter_map(|path| path.to_str())
        .filter_map(|p| match config_parse(p) {
            Ok(cfg) => Some(Keyboard::new(cfg)),
            Err(e)  => { log::warn!("{p}: {e}"); None }
        })
        .collect()
}

impl Daemon {
    /// Create a new daemon, initialising the virtual keyboard and IPC server socket.
    pub fn new() -> Result<Self, String> {
        let vkbd = Vkbd::init("keyd virtual keyboard")?;
        let ipc_server = IpcServer::create().ok();
        if ipc_server.is_none() {
            log::warn!("IPC server unavailable (another daemon running, or permissions issue)");
        }
        Ok(Daemon {
            output: OutputState { vkbd, keystate: [0; 256], listeners: Vec::new(), msg_buf: Vec::new() },
            keyboards:  Vec::new(),
            devices:    Vec::new(),
            device_kbd: Vec::new(),
            kbd_rt:     Vec::new(),
            ipc_server,
            config_dir: "/etc/keyd".to_string(),
            grabbed_fds: Vec::new(),
        })
    }

    /// Parse a single `.conf` file and register the resulting keyboard config.
    pub fn load_config(&mut self, path: &str) -> Result<(), String> {
        let cfg = config_parse(path).map_err(|e| e.to_string())?;
        self.keyboards.push(Keyboard::new(cfg));
        self.sync_kbd_rt();
        Ok(())
    }

    /// Scan `dir` for `.conf` files and load each one. Returns the count loaded.
    pub fn load_configs_from_dir(&mut self, dir: &str) -> usize {
        self.config_dir = dir.to_string();
        let loaded = parse_config_dir(dir);
        let n = loaded.len();
        self.keyboards.extend(loaded);
        self.sync_kbd_rt();
        n
    }

    /// Keep `kbd_rt` index-aligned with `keyboards`. Every method that grows
    /// or replaces `keyboards` (`load_config`, `load_configs_from_dir`,
    /// `reload`) calls this immediately afterwards.
    fn sync_kbd_rt(&mut self) {
        self.kbd_rt.resize(self.keyboards.len(), KbdRuntime::IDLE);
    }

    /// Milliseconds until the earliest pending keyboard deadline, clamped at
    /// 0 if one is already overdue, or -1 if none is pending.
    fn next_timeout_ms(&self, now: i64) -> i64 {
        self.kbd_rt.iter()
            .filter(|rt| rt.deadline >= 0)
            .map(|rt| (rt.deadline - now).max(0))
            .min()
            .unwrap_or(-1)
    }

    /// Deliver a synthetic timeout tick to every keyboard whose deadline has
    /// passed — and only those.
    fn tick_due_keyboards(&mut self, now: i64) {
        let tick = KeyEvent { code: 0, pressed: 0, timestamp: now as i32 };
        for ki in 0..self.keyboards.len() {
            let d = self.kbd_rt[ki].deadline;
            if d >= 0 && d <= now {
                self.dispatch_kbd(ki, tick, now);
            }
        }
    }

    /// Feed one event to keyboard `kbd_idx` and record its next deadline.
    ///
    /// `event.timestamp` is when the event happened, which may be earlier than
    /// `now`; it is clamped into `[last event time, now]`.
    fn dispatch_kbd(&mut self, kbd_idx: usize, mut event: KeyEvent, now: i64) {
        let Daemon { output: out, keyboards, devices, device_kbd, grabbed_fds, kbd_rt, .. } = self;

        // Raw fds of grabbed, non-virtual physical devices for this keyboard,
        // consumed by DaemonOutput::on_layer_change for the layer_indicator LED.
        // That is the only reader, it is Linux-only, and it does nothing unless
        // layer_indicator is set — so on every other path leave the buffer empty
        // rather than refilling it once per key event.
        grabbed_fds.clear();
        #[cfg(target_os = "linux")]
        if keyboards[kbd_idx].config.layer_indicator != 0 {
            grabbed_fds.extend(
                devices.iter()
                    .zip(device_kbd.iter())
                    .filter(|(dev, ki)| **ki == Some(kbd_idx) && dev.grabbed && !dev.is_virtual)
                    .map(|(dev, _)| dev.fd),
            );
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (&devices, &device_kbd);

        let rt = &mut kbd_rt[kbd_idx];
        let time = i64::from(event.timestamp).clamp(rt.last_time, now.max(rt.last_time));
        event.timestamp = time as i32;
        rt.last_time = time;
        let mut adapter = DaemonOutput {
            vkbd:       &out.vkbd,
            keystate:   &mut out.keystate,
            listeners:  &mut out.listeners,
            msg_buf:    &mut out.msg_buf,
            device_fds: grabbed_fds,
        };
        let next = keyboards[kbd_idx].kbd_process_events(&mut adapter, &[event]);
        // The return value is this keyboard's own earliest pending timeout,
        // relative to the event's time, so it replaces (not merely tightens)
        // the stored deadline.
        rt.deadline = if next > 0 { time + next } else { -1 };
    }

    fn reload(&mut self) {
        self.keyboards = parse_config_dir(&self.config_dir);
        // Fresh keyboards: no pending deadlines, and LED state unknown.
        self.kbd_rt.clear();
        self.sync_kbd_rt();
        for i in 0..self.devices.len() {
            self.device_kbd[i] = manage_device(&self.keyboards, &mut self.devices[i]);
        }
        // Release all held virtual keys.
        for code in 0u8..=255 {
            if self.output.keystate[code as usize] != 0 {
                self.output.vkbd.send_key(code, 0);
                self.output.keystate[code as usize] = 0;
            }
        }
    }

    fn send_success(conn: &mut IpcStream) {
        let resp = IpcMessage::new(IpcMessageType::Success, 0);
        let _ = resp.write_to(conn);
    }

    fn send_fail(conn: &mut IpcStream, msg: &str) {
        let mut resp = IpcMessage::new(IpcMessageType::Fail, 0);
        resp.set_data(msg.as_bytes());
        let _ = resp.write_to(conn);
    }

    fn handle_client(&mut self, mut conn: IpcStream) {
        let Ok(msg) = IpcMessage::read_from(&mut conn) else { return };

        match IpcMessageType::try_from(msg.msg_type) {
            Ok(IpcMessageType::Reload) => {
                self.reload();
                Self::send_success(&mut conn);
            }

            Ok(IpcMessageType::Bind) => {
                let expr = msg.data_str().to_string();
                let mut ok = false;
                for kbd in &mut self.keyboards {
                    if config_add_entry(&mut kbd.config, &expr).is_ok() {
                        ok = true;
                    }
                }
                if ok { Self::send_success(&mut conn); }
                else  { Self::send_fail(&mut conn, "bind failed"); }
            }

            Ok(IpcMessageType::Macro) => {
                let src = msg.data_str().trim_end_matches('\n').to_string();
                let seq_us = msg.timeout as u64;
                match crate::config_parse::config_parse_macro_expression(&src) {
                    Ok(mac) => {
                        let mut out = VkbdOutput { vkbd: &self.output.vkbd };
                        Keyboard::macro_execute_blocking(&mut out, &mac, seq_us);
                        Self::send_success(&mut conn);
                    }
                    Err(e) => Self::send_fail(&mut conn, &e.to_string()),
                }
            }

            Ok(IpcMessageType::Input) => {
                let text   = msg.data_str().to_string();
                let delay  = msg.timeout;
                input_text(&self.output.vkbd, &text, delay);
                Self::send_success(&mut conn);
            }

            Ok(IpcMessageType::LayerListen) => {
                // Keep the connection open for streaming; dropped when a write fails.
                self.output.listeners.push(conn);
                // Don't send a response — the connection stays open for streaming.
            }

            _ => Self::send_fail(&mut conn, "unknown command"),
        }
    }

    /// Enter the main event loop. Blocks until the process is killed or an unrecoverable error occurs.
    pub fn run(&mut self) -> Result<(), String> {
        self.sync_kbd_rt();
        self.devices = Device::scan();
        self.device_kbd = self.devices.iter_mut()
            .map(|dev| manage_device(&self.keyboards, dev))
            .collect();

        if self.devices.is_empty() {
            log::warn!("No input devices found at startup (waiting for hot-plug).");
        }

        #[cfg(unix)]
        { self.run_loop_unix() }
        #[cfg(windows)]
        { self.run_loop_windows() }
    }

    /// poll(2)-based event loop shared by Linux and macOS.
    ///
    /// On Linux, sets real-time scheduling (`SCHED_FIFO`) and locks process memory
    /// (`mlockall`) before entering the loop to reduce input latency.
    #[cfg(unix)]
    fn run_loop_unix(&mut self) -> Result<(), String> {
        // Linux: real-time scheduling and memory locking for low input latency.
        #[cfg(target_os = "linux")]
        {
            let sp = libc::sched_param { sched_priority: REALTIME_SCHED_PRIORITY };
            // SCHED_RESET_ON_FORK: anything this thread forks or spawns —
            // notably command(...) children — starts as plain SCHED_OTHER
            // instead of inheriting realtime FIFO priority, where a CPU-bound
            // command could starve the desktop. Done here rather than via a
            // pre_exec reset so spawn keeps its posix_spawn fast path.
            // SAFETY: pid 0 means current process; SCHED_FIFO with priority 49 is a valid real-time policy.
            if unsafe { libc::sched_setscheduler(0, libc::SCHED_FIFO | libc::SCHED_RESET_ON_FORK, &sp) } != 0 {
                log::warn!("sched_setscheduler: {}", std::io::Error::last_os_error());
            }
            // SAFETY: MCL_CURRENT | MCL_FUTURE are valid mlockall flags with no memory-safety requirements.
            if unsafe { libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE) } != 0 {
                log::warn!("mlockall: {}", std::io::Error::last_os_error());
            }
        }

        // Linux-only: inotify watch for hot-plugged input devices.
        #[cfg(target_os = "linux")]
        let mut devmon: Option<inotify::Inotify> = {
            use inotify::{Inotify, WatchMask};
            Inotify::init().ok().and_then(|ino| {
                ino.watches().add("/dev/input/", WatchMask::CREATE).ok()?;
                Some(ino)
            })
        };

        let mut panic_state = PanicState::new();
        let mut late_events = LateEventLog::default();

        // Input lag on macOS largely comes from this thread being throttled
        // at default QoS; Linux gets SCHED_FIFO above instead.
        #[cfg(target_os = "macos")]
        crate::macos_input::set_user_interactive_qos();

        // The pollfd set only changes when a device is added or removed, so it
        // is built once and reused. Rebuilding it per iteration would mean a
        // heap allocation on every key event and every timeout tick.
        let mut pfds: Vec<libc::pollfd> = Vec::new();
        let mut pfds_dirty = true;
        let mut dev_count = 0usize;
        let mut ipc_pfd_idx: Option<usize> = None;
        #[cfg(target_os = "linux")]
        let mut devmon_pfd_idx: Option<usize> = None;
        #[cfg(target_os = "linux")]
        let mut vkbd_pfd_idx = 0usize;

        loop {
            // ── Build pollfd array ────────────────────────────────────────
            if pfds_dirty {
                pfds.clear();
                pfds.extend(self.devices.iter().map(|d| libc::pollfd {
                    fd: d.fd, events: libc::POLLIN | libc::POLLERR, revents: 0,
                }));
                dev_count = pfds.len();

                ipc_pfd_idx = self.ipc_server.as_ref().map(IpcServer::as_raw_fd).map(|fd| {
                    let idx = pfds.len();
                    pfds.push(libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
                    idx
                });

                #[cfg(target_os = "linux")]
                {
                    use std::os::unix::io::AsRawFd;
                    devmon_pfd_idx = devmon.as_ref().map(|ino| {
                        let idx = pfds.len();
                        pfds.push(libc::pollfd { fd: ino.as_raw_fd(), events: libc::POLLIN, revents: 0 });
                        idx
                    });

                    // Virtual keyboard fd: receives EV_LED feedback from the OS.
                    vkbd_pfd_idx = pfds.len();
                    pfds.push(libc::pollfd { fd: self.output.vkbd.keyboard_fd(), events: libc::POLLIN, revents: 0 });
                }

                pfds_dirty = false;
            }

            for pfd in &mut pfds {
                pfd.revents = 0;
            }

            // ── Poll ──────────────────────────────────────────────────────
            let timeout_ms = self.next_timeout_ms(current_time_ms());
            let poll_timeout = if timeout_ms < 0 { -1i32 }
                               else { timeout_ms.min(i32::MAX as i64) as i32 };
            // SAFETY: pfds is a valid, contiguous slice; nfds is the exact slice length; timeout is valid.
            let poll_ret = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, poll_timeout) };
            let now = current_time_ms();

            if poll_ret < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::Interrupted {
                    log::error!("poll failed: {err}");
                }
                continue;
            }

            // ── Device events ─────────────────────────────────────────────
            // Drained *before* due timeouts fire: under load the loop can wake
            // late with a key event already queued that happened before a
            // deadline (e.g. the release of a quick tap). Feeding it first,
            // at its own time, lets the engine resolve it as a tap instead of
            // the timeout winning and resolving a hold.
            for (i, pfd) in pfds.iter().enumerate().take(dev_count) {
                if pfd.revents == 0 { continue; }
                let kbd_idx = self.device_kbd[i];
                loop {
                    let devev = match self.devices[i].read_event() {
                        ReadResult::Event(ev) => ev,
                        // Raw event consumed but nothing to dispatch — more may
                        // be queued, so keep draining rather than re-polling.
                        ReadResult::Ignored => continue,
                        ReadResult::Idle => break,
                    };
                    match devev.event_type {
                        DeviceEventType::Removed => {
                            log::info!("DEVICE: removed {}", self.devices[i].path);
                            self.devices[i].fd = -1;
                            break;
                        }
                        DeviceEventType::Key => {
                            // Safety-exit if backspace + enter + escape all held.
                            if !self.devices[i].is_virtual {
                                panic_state.check(devev.code, devev.pressed != 0);
                            }
                            let time = devev.time_ms.unwrap_or(now);
                            late_events.note(now - time);
                            if let Some(ki) = kbd_idx {
                                let ev = KeyEvent {
                                    code:      devev.code,
                                    pressed:   devev.pressed,
                                    timestamp: time as i32,
                                };
                                self.dispatch_kbd(ki, ev, now);
                            }
                        }
                        _ => {}
                    }
                }
            }

            // ── Keyboard timeouts (only keyboards that are due) ───────────
            self.tick_due_keyboards(now);

            // ── Reap exited command(...) children ─────────────────────────
            reap_children();

            // ── IPC connections ───────────────────────────────────────────
            if ipc_pfd_idx.is_some_and(|idx| pfds[idx].revents & libc::POLLIN != 0) {
                let conn_opt = self.ipc_server.as_ref()
                    .and_then(|s| s.accept().ok());
                if let Some(conn) = conn_opt {
                    self.handle_client(conn);
                    // A `reload` re-runs manage_device over every device, so
                    // re-derive the pollfd set rather than reason about which
                    // IPC commands can and cannot disturb it.
                    pfds_dirty = true;
                }
            }

            // ── LED feedback from virtual keyboard → physical devices ──────
            #[cfg(target_os = "linux")]
            if pfds[vkbd_pfd_idx].revents & libc::POLLIN != 0 {
                while let Some((code, state)) = self.output.vkbd.read_led_event() {
                    for dev in &self.devices {
                        if dev.grabbed && !dev.is_virtual {
                            dev.set_led(code, state);
                        }
                    }
                }
            }

            // ── Hot-plug (Linux only) ─────────────────────────────────────
            #[cfg(target_os = "linux")]
            if let Some((_idx, ino)) = devmon_pfd_idx
                .filter(|&idx| pfds[idx].revents & libc::POLLIN != 0).zip(devmon.as_mut())
            {
                let mut buf = [0u8; 4096];
                if let Ok(events) = ino.read_events(&mut buf) {
                    for event in events {
                        if let Some(name) = event.name {
                            let name_str = name.to_str().unwrap_or("");
                            if name_str.starts_with("event") {
                                let path = format!("/dev/input/{name_str}");
                                if let Ok(mut dev) = Device::init(&path) {
                                    let kbd_idx = manage_device(&self.keyboards, &mut dev);
                                    log::info!("DEVICE: hot-plugged {path}");
                                    self.devices.push(dev);
                                    self.device_kbd.push(kbd_idx);
                                    pfds_dirty = true;
                                }
                            }
                        }
                    }
                }
            }

            // ── Compact removed devices ───────────────────────────────────
            let mut j = 0;
            for i in 0..self.devices.len() {
                if self.devices[i].fd != -1 {
                    self.devices.swap(i, j);
                    self.device_kbd.swap(i, j);
                    j += 1;
                }
            }
            if j != self.devices.len() {
                self.devices.truncate(j);
                self.device_kbd.truncate(j);
                pfds_dirty = true;
            }
        }
    }

    /// Channel-based event loop for Windows: the keyboard hook thread feeds a
    /// channel; engine timeouts bound the wait. The wait is additionally
    /// capped at 20 ms so queued IPC clients are serviced promptly (key
    /// events wake the loop immediately, so input latency is unaffected).
    #[cfg(windows)]
    fn run_loop_windows(&mut self) -> Result<(), String> {
        use std::sync::mpsc::RecvTimeoutError;

        // Take the receiver out of the hook device so blocking on it doesn't
        // hold a borrow of self.devices across dispatch_kbd calls.
        let rx = self.devices.first_mut()
            .and_then(|d| d.rx.take())
            .ok_or_else(|| "Windows keyboard hook unavailable".to_string())?;

        let mut panic_state = PanicState::new();

        loop {
            let timeout_ms = self.next_timeout_ms(current_time_ms());
            let wait_ms = if timeout_ms < 0 { 20 } else { timeout_ms.clamp(1, 20) } as u64;
            let recv = rx.recv_timeout(std::time::Duration::from_millis(wait_ms));
            let now = current_time_ms();

            // ── Keyboard timeouts (only keyboards that are due) ───────────
            self.tick_due_keyboards(now);

            // ── Key events (first blocking recv, then drain) ──────────────
            match recv {
                Ok((code, pressed)) => {
                    let kbd_idx = self.device_kbd.first().copied().flatten();
                    let mut pending = Some((code, pressed));
                    while let Some((code, pressed)) = pending.take() {
                        // Safety-exit if backspace + enter + escape all held.
                        panic_state.check(code, pressed != 0);
                        if let Some(ki) = kbd_idx {
                            let ev = KeyEvent { code, pressed, timestamp: now as i32 };
                            self.dispatch_kbd(ki, ev, now);
                        }
                        pending = rx.try_recv().ok();
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("keyboard hook thread terminated".to_string());
                }
            }

            // ── IPC connections queued by the pipe accept thread ──────────
            while let Some(conn) = self.ipc_server.as_ref().and_then(IpcServer::try_accept) {
                self.handle_client(conn);
            }
        }
    }
}

// ── Output adapters ────────────────────────────────────────────────────────

#[allow(dead_code)] // device_fds is read inside #[cfg(target_os = "linux")] only
struct DaemonOutput<'a> {
    vkbd:       &'a Vkbd,
    keystate:   &'a mut [u8; 256],
    listeners:  &'a mut Vec<IpcStream>,
    msg_buf:    &'a mut Vec<u8>,
    /// Raw fds of grabbed physical devices for this keyboard (layer_indicator LED).
    device_fds: &'a [RawFd],
}

impl<'a> Output for DaemonOutput<'a> {
    fn send_key(&mut self, code: u8, state: u8) {
        self.keystate[code as usize] = state;
        self.vkbd.send_key(code, state);
    }

    fn on_layer_change(&mut self, kbd: &Keyboard, layer_idx: usize, active: u8) {
        // Layer-indicator LED: set LED 1 on all associated devices to reflect
        // whether any non-layout layer is currently active.
        #[cfg(target_os = "linux")]
        if kbd.config.layer_indicator != 0 {
            let has_active = (1..kbd.config.layers.len()).any(|i| {
                kbd.config.layers[i].layer_type != LayerType::Layout
                    && kbd.layer_state[i].active != 0
            });
            // Deliberately rewritten on every layer change rather than only
            // when has_active flips: LED 1 is the CapsLock LED, which the
            // vkbd LED-feedback path also writes, so a "last written" cache
            // would go stale and leave the indicator wrong.
            for &fd in self.device_fds {
                write_led_fd(fd, 1, has_active);
            }
        }

        if self.listeners.is_empty() { return; }
        let layer = &kbd.config.layers[layer_idx];
        let prefix = if layer.layer_type == LayerType::Layout { b'/' }
                     else if active != 0 { b'+' } else { b'-' };
        self.msg_buf.clear();
        self.msg_buf.push(prefix);
        self.msg_buf.extend_from_slice(layer.name.as_bytes());
        self.msg_buf.push(b'\n');
        let msg_bytes = self.msg_buf.as_slice();
        // Drop (and thereby close) any listener whose connection has gone away.
        self.listeners.retain_mut(|stream| {
            use std::io::Write;
            stream.write_all(msg_bytes).is_ok()
        });
    }
}

/// Minimal Output adapter that routes directly to the virtual keyboard —
/// used for IPC macro execution outside a keyboard state machine.
struct VkbdOutput<'a> {
    vkbd: &'a Vkbd,
}
impl<'a> Output for VkbdOutput<'a> {
    fn send_key(&mut self, code: u8, state: u8) { self.vkbd.send_key(code, state); }
    fn on_layer_change(&mut self, _: &Keyboard, _: usize, _: u8) {}
}

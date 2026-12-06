//! Persistent connection to the Kohlrausch macropad.
//!
//! One `DeviceService` owns the serial port. A background thread keeps it open,
//! reconnects when the macropad is plugged in, and turns `EVENT HOST` lines from
//! the firmware into website/application actions. Sync and flashing borrow the
//! same connection, so the port is never opened twice (Windows serial ports are
//! exclusive).
//!
//! The firmware only reports *which key* was pressed. What happens is looked up
//! in the user's own saved profile, so the device cannot make the host run
//! anything the user did not configure.

use crate::config::{self, KeyAction, KEY_IDS};
use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

pub const USB_VENDOR_ID: u16 = 0x2E8A;
const LISTEN_WAIT: Duration = Duration::from_millis(500);
const RECONNECT_INTERVAL: Duration = Duration::from_secs(2);
const EVENT_REPEAT_GUARD: Duration = Duration::from_millis(400);
const MAX_LINE: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceIdentity {
    pub port: String,
    pub firmware_version: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostEvent {
    pub layer: u8,
    pub key_index: u8,
}

pub fn parse_hello(response: &str) -> Option<String> {
    let mut fields = response.split_whitespace();
    if fields.next()? != "KOHLRAUSCH/1"
        || fields.next()? != "DEVICE"
        || fields.next()? != config::BOARD_ID
    {
        return None;
    }
    let firmware_version = fields.next()?;
    if fields.next().is_some() || firmware_version.is_empty() {
        return None;
    }
    Some(firmware_version.to_owned())
}

pub fn parse_event(line: &str) -> Option<HostEvent> {
    let rest = line.strip_prefix("KOHLRAUSCH/1 EVENT HOST ")?;
    let mut fields = rest.split_whitespace();
    let layer = fields.next()?.strip_prefix("layer=")?.parse::<u8>().ok()?;
    let key_index = fields.next()?.strip_prefix("key=")?.parse::<u8>().ok()?;
    if fields.next().is_some() || !(1..=4).contains(&layer) || usize::from(key_index) >= KEY_IDS.len() {
        return None;
    }
    Some(HostEvent { layer, key_index })
}

/// An open, identified connection to the firmware's CDC interface.
pub struct Link {
    port: Box<dyn serialport::SerialPort>,
    pending: Vec<u8>,
    events: Vec<HostEvent>,
    pub identity: DeviceIdentity,
}

impl Link {
    /// Opens the port, asserts DTR (tells the firmware the app is listening for
    /// host events) and requires a successful `HELLO` handshake.
    pub fn open(port_name: &str) -> Result<Link, String> {
        let mut port = serialport::new(port_name, 115_200)
            .timeout(Duration::from_millis(300))
            .open()
            .map_err(|error| format!("Cannot open {port_name}: {error}"))?;
        let _ = port.write_request_to_send(false);
        let _ = port.write_data_terminal_ready(true);
        let _ = port.clear(serialport::ClearBuffer::All);
        let mut link = Link {
            port,
            pending: Vec::new(),
            events: Vec::new(),
            identity: DeviceIdentity {
                port: port_name.to_owned(),
                firmware_version: String::new(),
            },
        };
        link.send_line("KOHLRAUSCH/1 HELLO")?;
        let response = link.read_response(Duration::from_millis(1000))?;
        link.identity.firmware_version = parse_hello(&response)
            .ok_or_else(|| "The serial port did not identify as Kohlrausch firmware".to_owned())?;
        Ok(link)
    }

    pub fn send_line(&mut self, line: &str) -> Result<(), String> {
        let mut bytes = line.as_bytes().to_vec();
        bytes.push(b'\n');
        std::io::Write::write_all(&mut self.port, &bytes)
            .and_then(|()| std::io::Write::flush(&mut self.port))
            .map_err(|error| format!("Cannot write to the device: {error}"))
    }

    /// Returns the next complete line, or `None` if nothing arrived in `wait`.
    fn poll_line(&mut self, wait: Duration) -> Result<Option<String>, String> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
                let mut line: Vec<u8> = self.pending.drain(..=end).collect();
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return String::from_utf8(line)
                    .map(Some)
                    .map_err(|_| "Device response was not valid UTF-8".to_owned());
            }
            if self.pending.len() > MAX_LINE {
                self.pending.clear();
                return Err("Device response exceeded the expected length".to_owned());
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            self.port
                .set_timeout((deadline - now).max(Duration::from_millis(1)))
                .map_err(|error| format!("Cannot configure the device port: {error}"))?;
            let mut buffer = [0_u8; 128];
            match self.port.read(&mut buffer) {
                Ok(0) => {}
                Ok(count) => self.pending.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
                Err(error) => return Err(format!("Cannot read from the device: {error}")),
            }
        }
    }

    /// Reads the reply to a command. Host events that arrive in between are
    /// set aside and handled once the command is finished.
    pub fn read_response(&mut self, wait: Duration) -> Result<String, String> {
        let deadline = Instant::now() + wait;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.poll_line(remaining)? {
                None => return Err("Timed out waiting for the device response".to_owned()),
                Some(line) if line.is_empty() => continue,
                Some(line) => {
                    if let Some(event) = parse_event(&line) {
                        self.events.push(event);
                        continue;
                    }
                    return Ok(line);
                }
            }
        }
    }

    fn take_events(&mut self) -> Vec<HostEvent> {
        std::mem::take(&mut self.events)
    }
}

/// Opens the first USB serial port with the RP2040 vendor ID that answers the
/// Kohlrausch handshake.
pub fn find_device() -> Option<Link> {
    serialport::available_ports()
        .ok()?
        .into_iter()
        .filter(|port| {
            matches!(&port.port_type, serialport::SerialPortType::UsbPort(info) if info.vid == USB_VENDOR_ID)
        })
        .find_map(|port| Link::open(&port.port_name).ok())
}

pub struct DeviceService {
    link: Mutex<Option<Link>>,
    identity: Mutex<Option<DeviceIdentity>>,
    paused: AtomicBool,
}

impl Default for DeviceService {
    fn default() -> Self {
        Self {
            link: Mutex::new(None),
            identity: Mutex::new(None),
            paused: AtomicBool::new(false),
        }
    }
}

/// Resumes the background connection when a flash finishes, even on error.
pub struct PauseGuard<'a>(&'a DeviceService);

impl Drop for PauseGuard<'_> {
    fn drop(&mut self) {
        self.0.paused.store(false, Ordering::SeqCst);
    }
}

impl DeviceService {
    /// The currently connected device, without waiting on the port.
    pub fn identity(&self) -> Option<DeviceIdentity> {
        self.identity.lock().ok().and_then(|guard| guard.clone())
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    fn set_link(&self, slot: &mut Option<Link>, link: Option<Link>) {
        if let Ok(mut identity) = self.identity.lock() {
            *identity = link.as_ref().map(|link| link.identity.clone());
        }
        *slot = link;
    }

    /// Runs `operation` on the connected device, connecting first if needed.
    /// On failure the connection is dropped and re-established by the listener.
    pub fn with_link<T>(
        &self,
        app: Option<&AppHandle>,
        operation: impl FnOnce(&mut Link) -> Result<T, String>,
    ) -> Result<T, String> {
        if self.is_paused() {
            return Err("A firmware update is in progress.".to_owned());
        }
        let mut guard = self
            .link
            .lock()
            .map_err(|_| "Device connection lock is unavailable".to_owned())?;
        if guard.is_none() {
            let link = find_device();
            self.set_link(&mut guard, link);
        }
        let link = guard.as_mut().ok_or_else(|| {
            "No Kohlrausch firmware handshake was detected. Connect the macropad and refresh ports."
                .to_owned()
        })?;
        let result = operation(link);
        let events = link.take_events();
        if result.is_err() {
            self.set_link(&mut guard, None);
        }
        drop(guard);
        if let Some(app) = app {
            let mut repeat_guard = HashMap::new();
            for event in events {
                dispatch(app, event, &mut repeat_guard);
            }
        }
        result
    }

    /// Stops the background connection (for flashing) and hands over the open
    /// link, if any. The connection resumes when the guard is dropped.
    pub fn pause(&self) -> (PauseGuard<'_>, Option<Link>) {
        self.paused.store(true, Ordering::SeqCst);
        let taken = match self.link.lock() {
            Ok(mut guard) => {
                let link = guard.take();
                if let Ok(mut identity) = self.identity.lock() {
                    *identity = None;
                }
                link
            }
            Err(_) => None,
        };
        (PauseGuard(self), taken)
    }

    /// Stores a link opened elsewhere (after a verified flash).
    pub fn adopt(&self, link: Link) {
        if let Ok(mut guard) = self.link.lock() {
            self.set_link(&mut guard, Some(link));
        }
    }

    /// Background thread: keeps the device connected and runs host actions.
    /// It sleeps in blocking reads, so it costs almost nothing while idle.
    pub fn spawn_listener(self: Arc<Self>, app: AppHandle) {
        std::thread::Builder::new()
            .name("kohlrausch-device".into())
            .spawn(move || {
                let mut repeat_guard: HashMap<(u8, u8), Instant> = HashMap::new();
                loop {
                    if self.is_paused() {
                        std::thread::sleep(LISTEN_WAIT);
                        continue;
                    }
                    let (events, connected) = {
                        let Ok(mut guard) = self.link.lock() else { return };
                        if guard.is_none() {
                            let link = find_device();
                            self.set_link(&mut guard, link);
                        }
                        match guard.as_mut() {
                            None => (Vec::new(), false),
                            Some(link) => match link.poll_line(LISTEN_WAIT) {
                                Ok(line) => {
                                    if let Some(event) = line.as_deref().and_then(parse_event) {
                                        link.events.push(event);
                                    }
                                    (link.take_events(), true)
                                }
                                Err(_) => {
                                    self.set_link(&mut guard, None);
                                    (Vec::new(), false)
                                }
                            },
                        }
                    };
                    for event in events {
                        dispatch(&app, event, &mut repeat_guard);
                    }
                    if !connected {
                        std::thread::sleep(RECONNECT_INTERVAL);
                    }
                }
            })
            .expect("device listener thread must start");
    }
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct HostActionNotice {
    message: String,
}

fn notify(app: &AppHandle, message: String) {
    let _ = app.emit("kohlrausch://host-action", HostActionNotice { message });
}

fn dispatch(app: &AppHandle, event: HostEvent, repeat_guard: &mut HashMap<(u8, u8), Instant>) {
    let key = (event.layer, event.key_index);
    let now = Instant::now();
    if repeat_guard
        .get(&key)
        .is_some_and(|last| now.duration_since(*last) < EVENT_REPEAT_GUARD)
    {
        return;
    }
    repeat_guard.insert(key, now);

    let profile = match config::load_active_profile() {
        Ok(profile) => profile,
        Err(error) => return notify(app, format!("Key press ignored: {error}")),
    };
    let key_id = KEY_IDS[usize::from(event.key_index)];
    let Some(assignment) = profile
        .assignments
        .iter()
        .find(|item| item.layer == event.layer && item.key_id == key_id)
    else {
        return;
    };
    let label = format!("Layer {} · {}", event.layer, key_id.trim_start_matches("key-").replace('-', "."));
    let outcome = match &assignment.action {
        KeyAction::Website { url, .. } => open_url(url).map(|()| format!("{label} opened {url}")),
        KeyAction::Application { name, executable_path, application_id, arguments } => {
            launch_application(name, executable_path.as_deref(), application_id.as_deref(), arguments)
                .map(|()| format!("{label} launched {name}"))
        }
        // Device-side actions are performed by the firmware; a host event for
        // them means the profile changed since the last sync.
        _ => Err(format!("{label} is not a website or application key in the active profile. Sync again.")),
    };
    notify(app, outcome.unwrap_or_else(|error| error));
}

pub fn open_url(url: &str) -> Result<(), String> {
    if !config::valid_http_url(url) {
        return Err("Refusing to open a link that is not a valid HTTP or HTTPS URL".to_owned());
    }
    platform::shell_open(url, &[])
}

fn launch_application(
    name: &str,
    executable_path: Option<&str>,
    application_id: Option<&str>,
    arguments: &[String],
) -> Result<(), String> {
    if let Some(path) = executable_path {
        return std::process::Command::new(path)
            .args(arguments)
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("Cannot start {name}: {error}"));
    }
    if let Some(id) = application_id {
        return platform::launch_app_id(id).map_err(|error| format!("Cannot start {name}: {error}"));
    }
    platform::shell_open(name, arguments).map_err(|error| format!("Cannot start {name}: {error}"))
}

#[cfg(windows)]
mod platform {
    use std::os::windows::ffi::OsStrExt;

    fn wide(value: &str) -> Vec<u16> {
        std::ffi::OsStr::new(value).encode_wide().chain(std::iter::once(0)).collect()
    }

    fn quote(argument: &str) -> String {
        if !argument.is_empty() && !argument.contains([' ', '\t', '"']) {
            return argument.to_owned();
        }
        format!("\"{}\"", argument.replace('"', "\\\""))
    }

    /// ShellExecuteW: no command interpreter is involved, so characters such as
    /// `&` in a URL cannot run extra commands.
    pub fn shell_open(target: &str, arguments: &[String]) -> Result<(), String> {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        let operation = wide("open");
        let file = wide(target);
        let parameters = wide(&arguments.iter().map(|value| quote(value)).collect::<Vec<_>>().join(" "));
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                operation.as_ptr(),
                file.as_ptr(),
                if arguments.is_empty() { std::ptr::null() } else { parameters.as_ptr() },
                std::ptr::null(),
                1, // SW_SHOWNORMAL
            )
        };
        if result as isize > 32 {
            Ok(())
        } else {
            Err(format!("Windows could not open it (code {})", result as isize))
        }
    }

    pub fn launch_app_id(id: &str) -> Result<(), String> {
        shell_open(&format!("shell:AppsFolder\\{id}"), &[])
    }
}

#[cfg(not(windows))]
mod platform {
    pub fn shell_open(target: &str, arguments: &[String]) -> Result<(), String> {
        let mut command = if arguments.is_empty() && target.contains("://") {
            let mut command = std::process::Command::new("xdg-open");
            command.arg(target);
            command
        } else {
            let mut command = std::process::Command::new(target);
            command.args(arguments);
            command
        };
        command.spawn().map(|_| ()).map_err(|error| error.to_string())
    }

    pub fn launch_app_id(id: &str) -> Result<(), String> {
        std::process::Command::new("gtk-launch")
            .arg(id)
            .spawn()
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_parser_accepts_only_well_formed_host_events() {
        assert_eq!(
            parse_event("KOHLRAUSCH/1 EVENT HOST layer=2 key=8"),
            Some(HostEvent { layer: 2, key_index: 8 })
        );
        assert!(parse_event("KOHLRAUSCH/1 EVENT HOST layer=0 key=1").is_none());
        assert!(parse_event("KOHLRAUSCH/1 EVENT HOST layer=1 key=9").is_none());
        assert!(parse_event("KOHLRAUSCH/1 EVENT HOST layer=1 key=1 extra").is_none());
        assert!(parse_event("KOHLRAUSCH/1 CONFIG OK 64").is_none());
    }

    #[test]
    fn hello_parser_requires_the_exact_board_and_version() {
        assert_eq!(
            parse_hello("KOHLRAUSCH/1 DEVICE kohlrausch-rp2040-macropad 0.2.0+20261206"),
            Some("0.2.0+20261206".to_owned())
        );
        assert!(parse_hello("KOHLRAUSCH/1 DEVICE other-board 0.1.0").is_none());
        assert!(parse_hello("KOHLRAUSCH/1 DEVICE kohlrausch-rp2040-macropad").is_none());
    }

    #[test]
    fn non_http_links_are_never_opened() {
        assert!(open_url("file:///C:/Windows/System32/calc.exe").is_err());
        assert!(open_url("javascript:alert(1)").is_err());
    }
}

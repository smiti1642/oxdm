//! The oxvif HTTP service, run by the bundled CLI as a child process.
//!
//! OxDM writes the cameras of its device list to the standard input of the
//! CLI, so their passwords reach no file, and asks it to stop over the same
//! pipe. When OxDM ends for any reason the pipe closes and the service stops
//! itself, which is why the child is not killed on drop.

#[cfg(test)]
mod tests;
mod view;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use dioxus::prelude::*;
use serde::Deserialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::Notify,
    time::timeout,
};
use zeroize::Zeroizing;

pub use view::HttpServiceView;

use crate::state::{Credentials, DeviceEntry};

pub const DEFAULT_PORT: u16 = 8787;
/// What `describe --grammar` names the contract this module speaks.
pub const HOSTED_SERVICE: &str = "serve_stdin_v1";
/// The CLI accepts no more cameras in one document.
pub const MAX_CAMERAS: usize = 1024;
const MAX_REQUESTS: usize = 200;
const MAX_NOTICES: usize = 5;
const MAX_ID_LENGTH: usize = 48;
/// The CLI waits ten seconds for the cameras. Simulated cameras take longer to start.
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// The CLI gives running requests ten seconds to finish.
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(150);
const TOKEN_FILE: &str = "http-service-token";
const TOKEN_BYTES: usize = 32;
/// The CLI refuses a shorter token.
const MIN_TOKEN_LENGTH: usize = 16;

/// Which cameras the service offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The cameras of OxDM's device list, with the logins OxDM holds.
    DeviceList,
    /// The cameras registered with the oxvif CLI.
    CliRegistry,
    /// The simulated cameras of a fleet manifest.
    Mock,
}

/// One camera as the service gets it.
#[derive(Clone, Debug, PartialEq)]
pub struct Camera {
    pub id: String,
    pub name: String,
    pub target: String,
    pub login: Option<Credentials>,
}

/// Lowercase ASCII letters and digits of `text`, with one `-` for whatever
/// stands between them.
fn slug(text: &str) -> String {
    let mut slug = String::new();
    for character in text.chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.truncate(MAX_ID_LENGTH);
    slug.truncate(slug.trim_end_matches('-').len());
    slug
}

/// Host and port of a device address: what tells two cameras apart.
fn host_slug(addr: &str) -> String {
    let rest = addr.split_once("://").map_or(addr, |(_, rest)| rest);
    slug(rest.split(['/', '?', '#']).next().unwrap_or(rest))
}

/// IDs for the paths of the service, from `(name, address)` pairs. A camera
/// gets its name if no other has it, else its name with its address. The IDs
/// depend on names and addresses only, not on the order of the list, so that
/// the URLs of a client survive a restart and a new scan.
pub fn device_ids(devices: &[(&str, &str)]) -> Vec<String> {
    let named: Vec<String> = devices
        .iter()
        .map(|(name, addr)| match slug(name) {
            name if name.is_empty() => format!("camera-{}", host_slug(addr)),
            name => name,
        })
        .collect();
    let mut holders: HashMap<&str, usize> = HashMap::new();
    for id in &named {
        *holders.entry(id).or_default() += 1;
    }
    let mut ids: Vec<String> = named
        .iter()
        .zip(devices)
        .map(|(id, (_, addr))| {
            let id = if holders[id.as_str()] > 1 {
                format!("{id}-{}", host_slug(addr))
            } else {
                id.clone()
            };
            id.trim_end_matches('-').to_owned()
        })
        .collect();
    // What is still the same gets a number, in the order of the addresses.
    let mut order: Vec<usize> = (0..devices.len()).collect();
    order.sort_by_key(|&index| (devices[index].1, devices[index].0));
    let mut taken = HashSet::new();
    for index in order {
        let base = match ids[index].as_str() {
            "" => "camera".to_owned(),
            id => id.to_owned(),
        };
        let mut id = base.clone();
        let mut number = 2;
        while !taken.insert(id.clone()) {
            id = format!("{base}-{number}");
            number += 1;
        }
        ids[index] = id;
    }
    ids
}

/// The cameras of the device list, with the login OxDM would use for each.
pub fn cameras(
    devices: &[DeviceEntry],
    credentials: impl Fn(&DeviceEntry) -> Credentials,
) -> Vec<Camera> {
    let pairs: Vec<(&str, &str)> = devices
        .iter()
        .map(|device| (device.name.as_str(), device.addr.as_str()))
        .collect();
    device_ids(&pairs)
        .into_iter()
        .zip(devices)
        .map(|(id, device)| {
            let login = credentials(device);
            Camera {
                id,
                name: device.name.trim().to_owned(),
                target: device.addr.clone(),
                // The CLI wants both or neither.
                login: (!login.username.trim().is_empty() && !login.password.is_empty())
                    .then_some(login),
            }
        })
        .collect()
}

/// The line the CLI reads with `--cameras-stdin`. It holds passwords.
pub fn cameras_document(cameras: &[Camera]) -> Zeroizing<String> {
    let devices: Vec<serde_json::Value> = cameras
        .iter()
        .map(|camera| {
            let mut device = serde_json::json!({"id": camera.id, "target": camera.target});
            if !camera.name.is_empty() {
                device["name"] = camera.name.as_str().into();
            }
            if let Some(login) = &camera.login {
                device["username"] = login.username.trim().into();
                device["password"] = login.password.as_str().into();
            }
            device
        })
        .collect();
    Zeroizing::new(serde_json::json!({"schema_version": 1, "devices": devices}).to_string())
}

pub fn token_path() -> Option<PathBuf> {
    crate::persist::oxdm_dir().map(|directory| directory.join(TOKEN_FILE))
}

fn is_token(token: &str) -> bool {
    token.len() >= MIN_TOKEN_LENGTH && token.bytes().all(|byte| byte.is_ascii_graphic())
}

/// The token of the service, made on first use. It stays the same afterwards,
/// so that clients keep working.
pub fn load_or_create_token(path: &Path) -> io::Result<String> {
    match std::fs::read_to_string(path) {
        Ok(token) if is_token(token.trim()) => Ok(token.trim().to_owned()),
        _ => replace_token(path),
    }
}

/// Write a new token. Clients with the old one are refused from the next start.
pub fn replace_token(path: &Path) -> io::Result<String> {
    let mut bytes = [0_u8; TOKEN_BYTES];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    io::Write::write_all(&mut options.open(path)?, token.as_bytes())?;
    Ok(token)
}

/// What to start.
pub struct Launch {
    pub executable: PathBuf,
    pub token_file: PathBuf,
    pub port: u16,
    pub cameras: LaunchCameras,
}

pub enum LaunchCameras {
    /// The document of [`cameras_document`].
    Supplied(Zeroizing<String>),
    Registered,
    Mock(PathBuf),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Phase {
    #[default]
    Stopped,
    Starting,
    Running(Running),
    Stopping,
    Failed(Failure),
}

impl Phase {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Starting | Self::Running(_) | Self::Stopping)
    }
}

/// The ready line of the CLI.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Running {
    pub url: String,
    pub version: String,
    pub mode: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Failure {
    /// The CLI could not be started.
    Spawn(String),
    /// The CLI refused to start the service; its own message.
    Refused(String),
    /// No ready line arrived in time.
    NotReady,
    /// The service ended although nobody stopped it.
    Ended(Option<i32>),
}

/// One line of the request log of the CLI.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Request {
    pub unix_ms: u64,
    pub method: String,
    pub endpoint: String,
    pub device_id: Option<String>,
    pub status: u16,
    pub elapsed_ms: u64,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    /// Grows with every change.
    pub revision: u64,
    pub phase: Phase,
    /// The latest requests, oldest first.
    pub requests: VecDeque<Request>,
    /// What the CLI wrote besides requests, such as a warning.
    pub notices: Vec<String>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<Snapshot>,
    stop: Notify,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, Snapshot> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn update(&self, change: impl FnOnce(&mut Snapshot)) {
        let mut state = self.state();
        change(&mut state);
        state.revision += 1;
    }

    fn record(&self, line: &str) {
        self.update(|state| match serde_json::from_str::<Request>(line) {
            Ok(request) => {
                if state.requests.len() == MAX_REQUESTS {
                    state.requests.pop_front();
                }
                state.requests.push_back(request);
            }
            Err(_) if !line.trim().is_empty() && state.notices.len() < MAX_NOTICES => {
                state.notices.push(line.trim().to_owned());
            }
            Err(_) => {}
        });
    }
}

/// Starts, follows and stops one service at a time.
#[derive(Clone, Default)]
pub struct Controller(Arc<Shared>);

impl Controller {
    /// Returns `false` while a service is running, starting or stopping.
    pub fn start(&self, launch: Launch) -> bool {
        {
            let mut state = self.0.state();
            if state.phase.is_active() {
                return false;
            }
            *state = Snapshot {
                revision: state.revision + 1,
                phase: Phase::Starting,
                ..Snapshot::default()
            };
        }
        let shared = self.0.clone();
        tokio::spawn(async move {
            let end = supervise(&shared, launch).await;
            shared.update(|state| state.phase = end);
        });
        true
    }

    pub fn stop(&self) {
        let mut state = self.0.state();
        if matches!(state.phase, Phase::Starting | Phase::Running(_)) {
            state.phase = Phase::Stopping;
            state.revision += 1;
            // Keeps the request for a task that is not waiting yet.
            self.0.stop.notify_one();
        }
    }

    #[cfg(test)]
    pub fn snapshot(&self) -> Snapshot {
        self.0.state().clone()
    }

    pub fn snapshot_after(&self, revision: u64) -> Option<Snapshot> {
        let state = self.0.state();
        (state.revision != revision).then(|| state.clone())
    }
}

/// The first line of the CLI: ready, or the error that ended it.
#[derive(Deserialize)]
struct FirstLine {
    event: Option<String>,
    error: Option<ErrorBody>,
}

#[derive(Deserialize)]
struct ErrorBody {
    message: String,
}

fn first_line(line: &str) -> Result<Running, Failure> {
    let unexpected = || Failure::Refused(line.chars().take(300).collect());
    let parsed: FirstLine = serde_json::from_str(line).map_err(|_| unexpected())?;
    match (parsed.event.as_deref(), parsed.error) {
        (Some("ready"), _) => serde_json::from_str(line).map_err(|_| unexpected()),
        (_, Some(error)) => Err(Failure::Refused(error.message)),
        _ => Err(unexpected()),
    }
}

fn command(launch: &Launch) -> Command {
    let mut command = Command::new(&launch.executable);
    // `--jsonl` puts an error on one line; `--json` spreads it over several.
    command
        .args(["serve", "--jsonl", "--non-interactive", "--control-stdin"])
        .arg("--listen")
        .arg(format!("127.0.0.1:{}", launch.port))
        .arg("--token-file")
        .arg(&launch.token_file);
    match &launch.cameras {
        LaunchCameras::Supplied(_) => {
            command.arg("--cameras-stdin");
        }
        LaunchCameras::Mock(manifest) => {
            command.arg("--mock").arg(manifest);
        }
        LaunchCameras::Registered => {}
    }
    command
        .env_remove("OXVIF_USERNAME")
        .env_remove("OXVIF_PASSWORD")
        .env_remove("OXVIF_DEVICE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    command
}

/// Run one service to its end and say how it ended.
async fn supervise(shared: &Arc<Shared>, launch: Launch) -> Phase {
    let mut child = match command(&launch).spawn() {
        Ok(child) => child,
        Err(error) => return Phase::Failed(Failure::Spawn(error.to_string())),
    };
    let mut input = child.stdin.take().expect("piped stdin");
    let mut output = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
    let log = child.stderr.take().expect("piped stderr");
    let recorder = shared.clone();
    // Both pipes are read to their end, or the CLI would block on a full one.
    tokio::spawn(async move {
        let mut log = BufReader::new(log).lines();
        while let Ok(Some(line)) = log.next_line().await {
            recorder.record(&line);
        }
    });
    if let LaunchCameras::Supplied(document) = &launch.cameras {
        let written = async {
            input.write_all(document.as_bytes()).await?;
            input.write_all(b"\n").await?;
            input.flush().await
        };
        if let Err(error) = written.await {
            let _ = child.kill().await;
            return Phase::Failed(Failure::Spawn(error.to_string()));
        }
    }
    drop(launch);

    let first = tokio::select! {
        line = timeout(READY_TIMEOUT, output.next_line()) => line,
        () = shared.stop.notified() => return stop(child, input).await,
    };
    let running = match first {
        Ok(Ok(Some(line))) => first_line(&line),
        Ok(_) => Err(Failure::Ended(
            child.wait().await.ok().and_then(|s| s.code()),
        )),
        Err(_) => Err(Failure::NotReady),
    };
    let running = match running {
        Ok(running) => running,
        Err(failure) => {
            let _ = child.kill().await;
            return Phase::Failed(failure);
        }
    };
    shared.update(|state| state.phase = Phase::Running(running));
    tokio::spawn(async move { while let Ok(Some(_)) = output.next_line().await {} });

    tokio::select! {
        () = shared.stop.notified() => stop(child, input).await,
        status = child.wait() => Phase::Failed(Failure::Ended(status.ok().and_then(|s| s.code()))),
    }
}

/// Ask the service to stop, and end it when it does not.
async fn stop(mut child: Child, mut input: ChildStdin) -> Phase {
    let _ = input.write_all(b"stop\n").await;
    let _ = input.flush().await;
    drop(input);
    if timeout(STOP_TIMEOUT, child.wait()).await.is_err() {
        let _ = child.kill().await;
    }
    Phase::Stopped
}

/// Whether this CLI can be started the way this module does.
pub async fn is_supported(executable: &Path) -> bool {
    crate::console::process::load_grammar(executable)
        .await
        .is_ok_and(|grammar| grammar.hosts_service())
}

/// What the page and the top bar share.
#[derive(Clone, Copy)]
pub struct HttpServiceState {
    controller: Signal<Controller>,
    pub snapshot: Signal<Snapshot>,
    pub source: Signal<Source>,
    pub manifest: Signal<Option<PathBuf>>,
    pub port: Signal<String>,
}

impl HttpServiceState {
    pub fn controller(&self) -> Controller {
        self.controller.peek().clone()
    }
}

pub fn provide() -> HttpServiceState {
    let controller = use_signal(Controller::default);
    let mut snapshot = use_signal(Snapshot::default);
    use_future(move || async move {
        loop {
            let revision = snapshot.peek().revision;
            let next = controller.peek().snapshot_after(revision);
            if let Some(next) = next {
                snapshot.set(next);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    });
    use_context_provider(|| HttpServiceState {
        controller,
        snapshot,
        source: Signal::new(Source::DeviceList),
        manifest: Signal::new(None),
        port: Signal::new(DEFAULT_PORT.to_string()),
    })
}

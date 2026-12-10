//! ACP extensions: programs placed in front of every external agent, which observe (`read`), act
//! on (`act`) or intercept (`intercept`) its ACP flow, using ACP only. Declared in the `acp_extensions` user
//! setting; listing an extension there is the user's consent to its declared level.
//!
//! For each connection, every enabled extension gets its own instance. Its client port is its
//! standard I/O; its agent port is a local endpoint whose path it reads in
//! `ACP_EXTENSION_AGENT_PORT`. The flow never depends on an extension: one that fails to start,
//! exits, stalls or falls behind is bypassed, and each thread shows a warning on its next prompt.

mod port;
mod router;

use super::AcpSession;
use super::debug_log::{AcpDebugLog, AcpDebugMessageDirection};
use super::transport::OwnedChild;
use agent_client_protocol::{v1::schema as acp_v1, v2::schema as acp_v2};
use anyhow::{Context as _, Result};
use collections::HashMap;
use futures::{
    AsyncBufReadExt as _, AsyncWriteExt as _, Sink, SinkExt as _, StreamExt as _,
    channel::{mpsc, oneshot},
    io::BufReader,
    stream::BoxStream,
};
use gpui::{App, AppContext as _, AsyncApp, BackgroundExecutor, Global, Task, WeakEntity};
use project::{
    AgentId, AgentRegistryStore, Project, RegistryExtension, RegistryExtensionLevel,
    agent_server_store::{AgentInstallationLease, AgentServerCommand, AgentServerStore},
};
use router::{Level, Output, Port, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use settings::{RegisterSetting, Settings};
use std::{
    io,
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use task::{Shell, ShellBuilder};
use util::{ResultExt as _, process::Child};

/// How long an instance may take to connect to its agent port.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an intercepting instance may hold a request without emitting anything, by default.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Data waiting to be written to an instance beyond which it counts as stalled.
const MAX_QUEUED_BYTES: usize = 16 << 20;

#[derive(Clone, Debug, Default, PartialEq, RegisterSetting)]
pub struct AcpExtensionsSettings(pub Vec<AcpExtensionSettings>);

#[derive(Clone, Debug, PartialEq)]
pub struct AcpExtensionSettings {
    pub source: AcpExtensionSource,
    pub env: HashMap<String, String>,
    pub enabled: bool,
    pub stall_timeout: Duration,
    /// Intercepting only: the connection closes when the extension fails (§9.6).
    pub fail_closed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AcpExtensionSource {
    /// Installed from the ACP registry, with the level the user consented to.
    Registry { id: String, level: Option<String> },
    Local {
        manifest: PathBuf,
        command: PathBuf,
        args: Vec<String>,
    },
}

impl AcpExtensionSettings {
    /// What names the extension before it runs.
    pub fn label(&self) -> String {
        match &self.source {
            AcpExtensionSource::Registry { id, .. } => id.clone(),
            AcpExtensionSource::Local { manifest, .. } => read_manifest(manifest)
                .map_or_else(|_| manifest.display().to_string(), |(id, _)| id),
        }
    }

    /// Whether the extension intercepts, as its registry entry or its manifest declares.
    fn intercepts(&self, cx: &App) -> bool {
        match &self.source {
            AcpExtensionSource::Registry { id, .. } => AgentRegistryStore::try_global(cx)
                .is_some_and(|store| {
                    store.read(cx).extensions().iter().any(|extension| {
                        extension.id().as_ref() == id
                            && extension.level == RegistryExtensionLevel::Intercept
                    })
                }),
            AcpExtensionSource::Local { manifest, .. } => {
                read_manifest(manifest).is_ok_and(|(_, level)| level == Level::Intercept)
            }
        }
    }
}

/// The enabled intercepting extensions, in the order they are chained, client side first.
pub fn intercepting_acp_extensions(cx: &App) -> Vec<AcpExtensionSettings> {
    AcpExtensionsSettings::get_global(cx)
        .0
        .iter()
        .filter(|entry| entry.enabled && entry.intercepts(cx))
        .cloned()
        .collect()
}

impl Settings for AcpExtensionsSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self(
            content
                .acp_extensions
                .clone()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|entry| {
                    let source = match (entry.registry, entry.manifest, entry.command) {
                        (Some(id), _, _) => AcpExtensionSource::Registry {
                            id,
                            level: entry.level,
                        },
                        (None, Some(manifest), Some(command)) => AcpExtensionSource::Local {
                            manifest,
                            command,
                            args: entry.args,
                        },
                        _ => {
                            log::warn!(
                                "ACP extension ignored: it needs `registry`, or `manifest` and `command`"
                            );
                            return None;
                        }
                    };
                    Some(AcpExtensionSettings {
                        source,
                        env: entry.env,
                        enabled: entry.enabled.unwrap_or(true),
                        stall_timeout: entry
                            .stall_timeout
                            .map_or(STALL_TIMEOUT, Duration::from_secs),
                        fail_closed: entry.fail_closed.unwrap_or(false),
                    })
                })
                .collect(),
        )
    }
}

/// What an extension declares before it runs.
#[derive(Deserialize)]
struct Manifest {
    id: String,
    level: String,
}

fn read_manifest(path: &Path) -> Result<(String, Level)> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read manifest {}", path.display()))?;
    let manifest: Manifest = serde_json::from_str(&text)
        .with_context(|| format!("invalid manifest {}", path.display()))?;
    let level = Level::parse(&manifest.level)
        .with_context(|| format!("{}: unknown level {}", manifest.id, manifest.level))?;
    Ok((manifest.id, level))
}

/// The id, level and command of an extension, installing it from the registry if needed.
async fn resolve(
    entry: &AcpExtensionSettings,
    agent_server_store: &WeakEntity<AgentServerStore>,
    cx: &mut AsyncApp,
) -> Result<Resolved> {
    match &entry.source {
        AcpExtensionSource::Local {
            manifest,
            command,
            args,
        } => {
            let (id, level) = read_manifest(manifest)?;
            Ok(Resolved {
                id,
                level,
                command: AgentServerCommand {
                    path: command.clone(),
                    args: args.clone(),
                    env: Some(entry.env.clone()),
                },
                installation_lease: None,
            })
        }
        AcpExtensionSource::Registry {
            id,
            level: consented,
        } => {
            let extension = registry_extension(id, cx)
                .await
                .with_context(|| format!("{id} is not in the ACP registry"))?;
            let level = match extension.level {
                RegistryExtensionLevel::Read => Level::Read,
                RegistryExtensionLevel::Act => Level::Act,
                RegistryExtensionLevel::Intercept => Level::Intercept,
            };
            let consented = consented.as_deref().and_then(Level::parse);
            if consented.is_none_or(|consented| level > consented) {
                anyhow::bail!(
                    "{id} declares the {} level, beyond the one consented to",
                    level.name()
                );
            }
            let resolved = agent_server_store
                .update(cx, |store, cx| {
                    store.registry_extension_command(&extension, entry.env.clone(), cx)
                })?
                .await?;
            Ok(Resolved {
                id: id.clone(),
                level,
                command: resolved.command,
                installation_lease: resolved.installation_lease,
            })
        }
    }
}

/// An extension of the registry, once the registry is loaded: a connection can start before.
async fn registry_extension(id: &str, cx: &mut AsyncApp) -> Option<RegistryExtension> {
    let store = cx.update(|cx| AgentRegistryStore::try_global(cx))?;
    loop {
        let (loaded, notified) = cx.update(|cx| {
            let registry = store.read(cx);
            let extension = registry
                .extensions()
                .iter()
                .find(|extension| extension.id().as_ref() == id)
                .cloned();
            if extension.is_some() || !registry.is_loading() {
                return (Some(extension), None);
            }
            let (sender, receiver) = oneshot::channel();
            let mut sender = Some(sender);
            let subscription = cx.observe(&store, move |_, _| {
                if let Some(sender) = sender.take() {
                    sender.send(()).ok();
                }
            });
            (None, Some((receiver, subscription)))
        });
        if let Some(extension) = loaded {
            return extension;
        }
        if let Some((receiver, _subscription)) = notified {
            receiver.await.ok();
        }
    }
}

struct Resolved {
    id: String,
    level: Level,
    command: AgentServerCommand,
    installation_lease: Option<AgentInstallationLease>,
}

pub(super) type Lines = BoxStream<'static, io::Result<String>>;
pub(super) type LineSink = Pin<Box<dyn Sink<String, Error = io::Error> + Send>>;

/// A request an extension sends to one of the `_zed.dev/` methods Zed offers.
pub struct AcpExtensionHostRequest {
    /// The agent of the connection the extension instance belongs to.
    pub agent_id: AgentId,
    pub project: WeakEntity<Project>,
    /// The method, without its `_zed.dev/` prefix.
    pub method: String,
    pub params: Value,
}

type HostHandler = Rc<dyn Fn(AcpExtensionHostRequest, &mut App) -> Task<Result<Value>>>;

struct GlobalAcpExtensionHost(HostHandler);

impl Global for GlobalAcpExtensionHost {}

/// Sets what serves the extensions' requests to Zed, which lives above this crate.
pub fn set_acp_extension_host(
    handler: impl Fn(AcpExtensionHostRequest, &mut App) -> Task<Result<Value>> + 'static,
    cx: &mut App,
) {
    cx.set_global(GlobalAcpExtensionHost(Rc::new(handler)));
}

/// What the extensions of a connection ask of Zed itself.
enum HostEvent {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    TurnStarted {
        session_id: String,
    },
    TurnEnded {
        session_id: String,
        stop_reason: Option<String>,
    },
    Bypassed {
        session_id: String,
        extensions: Vec<String>,
    },
}

type Sessions = Rc<std::cell::RefCell<HashMap<acp_v2::SessionId, AcpSession>>>;

/// The extensions' side of a connection, for Zed itself: what they ask, and where Zed answers.
pub(super) struct Host {
    events: mpsc::UnboundedReceiver<HostEvent>,
    responses: mpsc::UnboundedSender<String>,
}

impl Host {
    fn closed() -> Self {
        Self {
            events: mpsc::unbounded().1,
            responses: mpsc::unbounded().0,
        }
    }

    /// Serves the extensions' requests to Zed and warns the sessions' threads about bypassed
    /// extensions, until the connection ends. `track_turns`: whether the threads track the
    /// turns extensions start, for agents that do not report their activity.
    pub(super) async fn serve(
        mut self,
        agent_id: AgentId,
        project: WeakEntity<Project>,
        sessions: Sessions,
        track_turns: bool,
        cx: &mut AsyncApp,
    ) {
        let thread_of = |session_id: &str| {
            sessions
                .borrow()
                .get(&acp_v2::SessionId::new(session_id))
                .map(|session| session.thread.clone())
        };
        let mut turns = HashMap::<String, oneshot::Sender<acp_v1::StopReason>>::default();
        while let Some(event) = self.events.next().await {
            match event {
                HostEvent::Request { id, method, params } => {
                    if !router::HOST_METHODS.contains(&method.as_str()) {
                        let response = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": "Method not found" },
                        });
                        self.responses.unbounded_send(response.to_string()).ok();
                        continue;
                    }
                    let request = AcpExtensionHostRequest {
                        agent_id: agent_id.clone(),
                        project: project.clone(),
                        method,
                        params,
                    };
                    let task = cx.update(|cx| match cx.try_global::<GlobalAcpExtensionHost>() {
                        Some(host) => (host.0.clone())(request, cx),
                        None => Task::ready(Err(anyhow::anyhow!("unknown method"))),
                    });
                    let responses = self.responses.clone();
                    cx.background_spawn(async move {
                        let response = match task.await {
                            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                            Err(error) => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": -32603, "message": format!("{error:#}") },
                            }),
                        };
                        responses.unbounded_send(response.to_string()).ok();
                    })
                    .detach();
                }
                HostEvent::TurnStarted { session_id } => {
                    if !track_turns {
                        continue;
                    }
                    let Some(thread) = thread_of(&session_id) else {
                        continue;
                    };
                    let (sender, receiver) = oneshot::channel();
                    turns.insert(session_id, sender);
                    thread
                        .update(cx, |thread, cx| thread.track_external_turn(receiver, cx))
                        .log_err();
                }
                HostEvent::Bypassed {
                    session_id,
                    extensions,
                } => {
                    let Some(thread) = thread_of(&session_id) else {
                        continue;
                    };
                    let notice = acp_v2::Notice::new(
                        acp_v2::NoticeSeverity::Warning,
                        format!("ACP extension not running: {}", extensions.join(", ")),
                    )
                    .description(
                        "It failed or stopped responding. The conversation goes on without it.",
                    );
                    thread
                        .update(cx, |thread, cx| thread.push_notice(notice, cx))
                        .log_err();
                }
                HostEvent::TurnEnded {
                    session_id,
                    stop_reason,
                } => {
                    if let Some(sender) = turns.remove(&session_id) {
                        let stop_reason = stop_reason
                            .and_then(|reason| serde_json::from_value(Value::String(reason)).ok())
                            .unwrap_or(acp_v1::StopReason::EndTurn);
                        sender.send(stop_reason).ok();
                    }
                }
            }
        }
    }
}

/// Puts the enabled extensions between the client and the agent's line streams. Returns the
/// streams the client uses, which are the agent's own when no extension is enabled, and what
/// the extensions ask of Zed.
pub(super) fn wrap(
    incoming: Lines,
    outgoing: LineSink,
    cwd: Option<PathBuf>,
    agent_server_store: WeakEntity<AgentServerStore>,
    debug_log: AcpDebugLog,
    cx: &AsyncApp,
) -> (Lines, LineSink, Host) {
    let entries: Vec<_> = cx.update(|cx| {
        AcpExtensionsSettings::get_global(cx)
            .0
            .iter()
            .filter(|entry| entry.enabled)
            .cloned()
            .collect()
    });
    if entries.is_empty() {
        return (incoming, outgoing, Host::closed());
    }
    let executor = cx.background_executor().clone();
    let (client_tx, client_rx) = mpsc::unbounded::<String>();
    let (to_client, from_router) = mpsc::unbounded::<io::Result<String>>();
    let (to_host, host_events) = mpsc::unbounded::<HostEvent>();
    let (host_responses_tx, host_responses) = mpsc::unbounded::<String>();
    let host = Host {
        events: host_events,
        responses: host_responses_tx,
    };
    // The flow waits in the channels while extensions are installed and started.
    cx.spawn(async move |cx| {
        let resolved = futures::future::join_all(entries.iter().map(|entry| {
            let mut cx = cx.clone();
            let agent_server_store = &agent_server_store;
            async move { resolve(entry, agent_server_store, &mut cx).await }
        }))
        .await;
        let mut pending = Vec::new();
        let mut not_started = Vec::new();
        for (entry, resolved) in entries.iter().zip(resolved) {
            let started = resolved.and_then(|resolved| {
                launch(resolved, entry, cwd.as_ref(), &debug_log, &executor, cx)
            });
            match started {
                Ok(instance) => pending.push(instance),
                Err(error) => {
                    let label = entry.label();
                    log::warn!("ACP extension {label} not started: {error:#}");
                    not_started.push(NotStarted {
                        id: label,
                        fail_closed: entry.fail_closed,
                    });
                }
            }
        }
        executor
            .spawn({
                let executor = executor.clone();
                async move {
                    let (instances, not_connected) = connect_all(pending, &executor).await;
                    not_started.extend(not_connected);
                    let edges = Edges {
                        agent_lines: incoming,
                        agent_sink: outgoing,
                        client_lines: client_rx,
                        to_client,
                        host_responses,
                        to_host,
                    };
                    run(instances, not_started, edges, executor).await;
                }
            })
            .detach();
    })
    .detach();
    let outgoing = client_tx.sink_map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe));
    (from_router.boxed(), Box::pin(outgoing), host)
}

/// A request for Zed, as the router emits it.
fn host_request(line: &str) -> Option<HostEvent> {
    let Value::Object(mut message) = serde_json::from_str(line).ok()? else {
        return None;
    };
    let method = message
        .get("method")?
        .as_str()?
        .strip_prefix(router::HOST_METHOD_PREFIX)?
        .to_string();
    Some(HostEvent::Request {
        id: message.remove("id")?,
        method,
        params: message.remove("params").unwrap_or(Value::Null),
    })
}

/// An instance started, waiting for it to connect to its agent port.
struct Pending {
    id: String,
    level: Level,
    process: Process,
    stdin: mpsc::UnboundedSender<String>,
    stdout: Lines,
    endpoint: port::Endpoint,
    queued: Arc<AtomicUsize>,
    stall_timeout: Duration,
    fail_closed: bool,
}

/// An instance's process, and the installation it runs from, kept until it is killed.
struct Process {
    _child: OwnedChild,
    _installation_lease: Option<AgentInstallationLease>,
}

fn launch(
    resolved: Resolved,
    entry: &AcpExtensionSettings,
    cwd: Option<&PathBuf>,
    debug_log: &AcpDebugLog,
    executor: &BackgroundExecutor,
    cx: &AsyncApp,
) -> Result<Pending> {
    let Resolved {
        id,
        level,
        command: extension_command,
        installation_lease,
    } = resolved;
    let endpoint = port::Endpoint::new(cx)?;
    let builder = ShellBuilder::new(&Shell::System, cfg!(windows))
        .non_interactive()
        .literal_args();
    let path = extension_command.path.display().to_string();
    let mut command = builder.build_std_command(Some(path.clone()), &extension_command.args);
    command.envs(extension_command.env.unwrap_or_default());
    command.env("ACP_EXTENSION_AGENT_PORT", endpoint.path());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let mut child = Child::spawn(command, Stdio::piped(), Stdio::piped(), Stdio::piped())
        .with_context(|| format!("{id}: cannot start {path}"))?;
    let stdin = child.stdin.take().context("no stdin")?;
    let stdout = child.stdout.take().context("no stdout")?;
    let stderr = child.stderr.take().context("no stderr")?;

    // Diagnostics go to the log and the ACP debug log, like an agent's.
    executor
        .spawn({
            let id = id.clone();
            let debug_log = debug_log.clone();
            async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Some(Ok(line)) = lines.next().await {
                    log::warn!("ACP extension {id}: {line}");
                    debug_log
                        .record_line(AcpDebugMessageDirection::Stderr, &format!("[{id}] {line}"));
                }
            }
        })
        .detach();

    let queued = Arc::new(AtomicUsize::new(0));
    let (stdin_tx, mut stdin_rx) = mpsc::unbounded::<String>();
    executor
        .spawn({
            let queued = queued.clone();
            async move {
                let mut stdin = stdin;
                while let Some(line) = stdin_rx.next().await {
                    let bytes = format!("{line}\n");
                    let written = stdin.write_all(bytes.as_bytes()).await;
                    queued.fetch_sub(line.len(), Ordering::Relaxed);
                    if written.is_err() {
                        break;
                    }
                }
            }
        })
        .detach();

    log::info!("ACP extension {id} ({}) started", level.name());
    Ok(Pending {
        id,
        level,
        process: Process {
            _child: OwnedChild(child),
            _installation_lease: installation_lease,
        },
        stdin: stdin_tx,
        stdout: BufReader::new(stdout).lines().boxed(),
        endpoint,
        queued,
        stall_timeout: entry.stall_timeout,
        fail_closed: entry.fail_closed && level == Level::Intercept,
    })
}

/// A running instance.
struct Instance {
    id: String,
    level: Level,
    /// Killed when the instance is bypassed, or with the connection.
    process: Option<Process>,
    /// Writers to the client port and the agent port.
    writers: [Option<mpsc::UnboundedSender<String>>; 2],
    /// Bytes sent to the writers and not written yet.
    queued: Arc<AtomicUsize>,
    stall_timeout: Duration,
    fail_closed: bool,
}

/// An extension that did not start.
struct NotStarted {
    id: String,
    fail_closed: bool,
}

/// Waits for every instance to connect to its agent port, before the first message (§9.2).
/// Instances that do not connect in time are left out, and their ids returned.
async fn connect_all(
    pending: Vec<Pending>,
    executor: &BackgroundExecutor,
) -> (Vec<(Instance, Lines, Lines)>, Vec<NotStarted>) {
    let connections = pending.into_iter().map(|pending| async move {
        let connection = pending
            .endpoint
            .accept(CONNECT_TIMEOUT, pending.queued.clone(), executor)
            .await;
        match connection {
            Ok(connection) => Ok((
                Instance {
                    id: pending.id,
                    level: pending.level,
                    process: Some(pending.process),
                    writers: [Some(pending.stdin), Some(connection.writer)],
                    queued: pending.queued,
                    stall_timeout: pending.stall_timeout,
                    fail_closed: pending.fail_closed,
                },
                pending.stdout,
                connection.lines,
            )),
            Err(error) => {
                log::warn!("ACP extension {} not started: {error:#}", pending.id);
                Err(NotStarted {
                    id: pending.id,
                    fail_closed: pending.fail_closed,
                })
            }
        }
    });
    let mut instances = Vec::new();
    let mut not_connected = Vec::new();
    for connection in futures::future::join_all(connections).await {
        match connection {
            Ok(instance) => instances.push(instance),
            Err(id) => not_connected.push(id),
        }
    }
    (instances, not_connected)
}

enum Event {
    /// A line from an instance's port, or `None` once the port is closed.
    Instance(usize, Port, Option<String>),
    Tick,
}

/// The router's surroundings: the agent, the client, and Zed itself.
struct Edges {
    agent_lines: Lines,
    agent_sink: LineSink,
    client_lines: mpsc::UnboundedReceiver<String>,
    to_client: mpsc::UnboundedSender<io::Result<String>>,
    /// Zed's responses to the requests it serves, which enter like the client's.
    host_responses: mpsc::UnboundedReceiver<String>,
    to_host: mpsc::UnboundedSender<HostEvent>,
}

struct Connection {
    router: Router,
    instances: Vec<Instance>,
    to_client: mpsc::UnboundedSender<io::Result<String>>,
    /// `None` once the client is done: the agent's input is then closed.
    to_agent: Option<mpsc::UnboundedSender<String>>,
    to_host: mpsc::UnboundedSender<HostEvent>,
    /// Why the connection closes: a fail-closed extension failed.
    closing: Option<String>,
}

impl Connection {
    fn dispatch(&mut self, outputs: Vec<Output>, now: Instant) {
        let mut queue = std::collections::VecDeque::from(outputs);
        while let Some(output) = queue.pop_front() {
            match output {
                Output::ToClient(line) => {
                    self.to_client.unbounded_send(Ok(line)).ok();
                }
                Output::ToHost(line) => {
                    if let Some(request) = host_request(&line) {
                        self.to_host.unbounded_send(request).ok();
                    }
                }
                Output::TurnStarted { session_id } => {
                    if let Value::String(session_id) = session_id {
                        let event = HostEvent::TurnStarted { session_id };
                        self.to_host.unbounded_send(event).ok();
                    }
                }
                Output::TurnEnded {
                    session_id,
                    stop_reason,
                } => {
                    if let Value::String(session_id) = session_id {
                        let event = HostEvent::TurnEnded {
                            session_id,
                            stop_reason,
                        };
                        self.to_host.unbounded_send(event).ok();
                    }
                }
                Output::Bypassed {
                    session_id,
                    extensions,
                } => {
                    if let Value::String(session_id) = session_id {
                        let event = HostEvent::Bypassed {
                            session_id,
                            extensions,
                        };
                        self.to_host.unbounded_send(event).ok();
                    }
                }
                Output::ToAgent(line) => {
                    if let Some(to_agent) = &self.to_agent {
                        to_agent.unbounded_send(line).ok();
                    }
                }
                Output::ToInstance { index, port, line } => {
                    let instance = &self.instances[index];
                    let Some(writer) = &instance.writers[port as usize] else {
                        continue;
                    };
                    if instance.queued.fetch_add(line.len(), Ordering::Relaxed) > MAX_QUEUED_BYTES {
                        queue.extend(self.fail(index, "fell behind", now));
                        continue;
                    }
                    writer.unbounded_send(line).ok();
                }
            }
        }
    }

    /// Bypasses an instance, stops writing to it and kills it.
    fn fail(&mut self, index: usize, reason: &str, now: Instant) -> Vec<Output> {
        if !self.router.is_alive(index) {
            return Vec::new();
        }
        let instance = &mut self.instances[index];
        instance.writers = [None, None];
        instance.process = None;
        if instance.fail_closed {
            log::error!(
                "ACP extension {} {reason}: closing the connection",
                instance.id
            );
            self.closing = Some(format!("{} {reason}", instance.id));
            return Vec::new();
        }
        log::warn!("ACP extension {} bypassed: {reason}", instance.id);
        self.router.fail(index, now)
    }
}

/// Routes the flow until the agent's output ends.
async fn run(
    instances: Vec<(Instance, Lines, Lines)>,
    not_started: Vec<NotStarted>,
    edges: Edges,
    executor: BackgroundExecutor,
) {
    let Edges {
        agent_lines,
        mut agent_sink,
        mut client_lines,
        to_client,
        mut host_responses,
        to_host,
    } = edges;
    let mut events = futures::stream::SelectAll::new();
    let mut running = Vec::new();
    for (index, (instance, stdout, agent_port)) in instances.into_iter().enumerate() {
        for (port, lines) in [(Port::Client, stdout), (Port::Agent, agent_port)] {
            let closed = futures::stream::once(async move { Event::Instance(index, port, None) });
            events.push(
                lines
                    .take_while(|line| futures::future::ready(line.is_ok()))
                    .map(move |line| Event::Instance(index, port, line.ok()))
                    .chain(closed)
                    .boxed(),
            );
        }
        running.push(instance);
    }
    events.push(
        futures::stream::unfold(executor.clone(), |executor| async move {
            executor.timer(Duration::from_secs(1)).await;
            Some((Event::Tick, executor))
        })
        .boxed(),
    );

    // Writes to the agent run on their own, so that a slow agent never blocks the routing.
    let (to_agent, mut agent_rx) = mpsc::unbounded::<String>();
    executor
        .spawn(async move {
            while let Some(line) = agent_rx.next().await {
                if agent_sink.send(line).await.is_err() {
                    break;
                }
            }
        })
        .detach();

    let mut connection = Connection {
        router: Router::new(
            running
                .iter()
                .map(|instance| (instance.id.clone(), instance.level, instance.stall_timeout))
                .collect(),
        ),
        instances: running,
        to_client,
        to_agent: Some(to_agent),
        to_host,
        closing: None,
    };
    for extension in not_started {
        if extension.fail_closed {
            connection.closing = Some(format!("{} did not start", extension.id));
        }
        connection.router.not_started(extension.id);
    }
    let mut agent_lines = agent_lines.fuse();
    while connection.closing.is_none() {
        let now = Instant::now();
        let outputs = futures::select_biased! {
            line = agent_lines.next() => match line {
                Some(Ok(line)) => connection.router.from_agent(line, now),
                Some(Err(error)) => {
                    connection.to_client.unbounded_send(Err(error)).ok();
                    continue;
                }
                None => break,
            },
            line = client_lines.next() => match line {
                Some(line) => connection.router.from_client(line, now),
                None => {
                    connection.to_agent = None;
                    continue;
                }
            },
            line = host_responses.next() => match line {
                Some(line) => connection.router.from_client(line, now),
                None => continue,
            },
            event = events.next() => match event {
                Some(Event::Instance(index, port, Some(line))) => {
                    connection.router.from_instance(index, port, line, now)
                }
                Some(Event::Instance(index, _, None)) => connection.fail(index, "exited", now),
                Some(Event::Tick) => {
                    let mut outputs = Vec::new();
                    for index in connection.router.stalled(now) {
                        outputs.extend(connection.fail(index, "stalled", now));
                    }
                    outputs
                }
                None => continue,
            },
        };
        connection.dispatch(outputs, now);
    }
    // Fail-closed: the client sees the connection end; dropping the edges closes the agent's
    // input and kills the instances.
    if let Some(reason) = connection.closing {
        let error = io::Error::other(format!(
            "ACP extension {reason}, which closes the connection"
        ));
        connection.to_client.unbounded_send(Err(error)).ok();
    }
}

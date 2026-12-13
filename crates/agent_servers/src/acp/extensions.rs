//! ACP extensions: programs placed in front of every external agent, which observe (`read`), act
//! on (`act`) or intercept (`intercept`) its ACP flow, using ACP only. Declared in the `acp_extensions` user setting; listing an extension
//! there is the user's consent to its declared level. A registry extension keeps the level it was
//! installed with: if the registry later declares a higher one, it does not run.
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
    AgentId, AgentRegistryStore, Project, ProjectEnvironment, RegistryExtension,
    agent_server_store::{
        AgentInstallationLease, AgentServerCommand, ResolvedAgentServerCommand,
        install_registry_extension,
    },
};
use router::{Level, Output, Port, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use settings::{AcpExtensionLevel, AcpExtensionOnFailure, RegisterSetting, Settings};
use std::{
    cell::RefCell,
    ffi::OsString,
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
use util::process::Child;

/// How long an instance may take to connect to its agent port.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an intercepting instance may hold a request without emitting anything, by default.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Data waiting to be written to an instance beyond which it counts as fallen behind.
const MAX_QUEUED_BYTES: usize = 16 << 20;

#[derive(Clone, Debug, Default, PartialEq, RegisterSetting)]
pub struct AcpExtensionsSettings(pub Vec<AcpExtensionSettings>);

#[derive(Clone, Debug, PartialEq)]
pub struct AcpExtensionSettings {
    pub source: AcpExtensionSource,
    pub env: HashMap<String, String>,
    pub enabled: bool,
    pub stall_timeout: Duration,
    pub on_failure: AcpExtensionOnFailure,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AcpExtensionSource {
    /// Installed from the ACP registry, with the level it was installed with.
    Registry {
        id: String,
        level: Option<AcpExtensionLevel>,
    },
    Local {
        manifest: PathBuf,
        command: PathBuf,
        args: Vec<String>,
    },
    /// An entry with neither `registry`, nor `manifest` and `command`: reported as not started.
    Incomplete,
}

impl Settings for AcpExtensionsSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self(
            content
                .acp_extensions
                .clone()
                .unwrap_or_default()
                .into_iter()
                .map(|entry| AcpExtensionSettings {
                    source: match (entry.registry, entry.manifest, entry.command) {
                        (Some(id), _, _) => AcpExtensionSource::Registry {
                            id,
                            level: entry.level,
                        },
                        (None, Some(manifest), Some(command)) => AcpExtensionSource::Local {
                            manifest,
                            command,
                            args: entry.args,
                        },
                        _ => AcpExtensionSource::Incomplete,
                    },
                    env: entry.env,
                    enabled: entry.enabled.unwrap_or(true),
                    // Zero would bypass an extension as soon as it holds a request.
                    stall_timeout: entry
                        .stall_timeout
                        .map_or(STALL_TIMEOUT, |seconds| Duration::from_secs(seconds.max(1))),
                    on_failure: entry.on_failure.unwrap_or_default(),
                })
                .collect(),
        )
    }
}

/// What an extension declares before it runs.
#[derive(Deserialize)]
struct Manifest {
    id: String,
    level: AcpExtensionLevel,
}

fn read_manifest(path: &Path) -> Result<Manifest> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read manifest {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("invalid manifest {}", path.display()))
}

impl From<AcpExtensionLevel> for Level {
    fn from(level: AcpExtensionLevel) -> Self {
        match level {
            AcpExtensionLevel::Read => Level::Read,
            AcpExtensionLevel::Act => Level::Act,
            AcpExtensionLevel::Intercept => Level::Intercept,
        }
    }
}

/// An extension that runs in the chain of intercepting extensions.
#[derive(Clone, Debug, PartialEq)]
pub struct InterceptingAcpExtension {
    pub source: AcpExtensionSource,
    pub name: String,
}

/// The enabled intercepting extensions, in the order they are chained, client side first.
pub fn intercepting_acp_extensions(cx: &App) -> Task<Vec<InterceptingAcpExtension>> {
    let registry = AgentRegistryStore::try_global(cx);
    let entries = AcpExtensionsSettings::get_global(cx)
        .0
        .iter()
        .filter(|entry| entry.enabled)
        .map(|entry| {
            let declared = match &entry.source {
                AcpExtensionSource::Registry { id, .. } => registry.as_ref().and_then(|store| {
                    store
                        .read(cx)
                        .extensions()
                        .iter()
                        .find(|extension| extension.id().as_ref() == id)
                        .map(|extension| extension.level)
                }),
                AcpExtensionSource::Local { .. } | AcpExtensionSource::Incomplete => None,
            };
            (entry.source.clone(), declared)
        })
        .collect::<Vec<_>>();
    // Local extensions declare their level in their manifest, a file read.
    cx.background_spawn(async move {
        entries
            .into_iter()
            .filter_map(|(source, declared)| {
                let (name, level) = match &source {
                    AcpExtensionSource::Registry { id, level } => {
                        let declared = declared?;
                        check_level(id, declared, *level).ok()?;
                        (id.clone(), declared)
                    }
                    AcpExtensionSource::Local { manifest, .. } => {
                        let manifest = read_manifest(manifest).ok()?;
                        (manifest.id, manifest.level)
                    }
                    AcpExtensionSource::Incomplete => return None,
                };
                (level == AcpExtensionLevel::Intercept)
                    .then_some(InterceptingAcpExtension { source, name })
            })
            .collect()
    })
}

/// A registry extension, installed and ready to start.
struct Installed {
    level: AcpExtensionLevel,
    command: AgentServerCommand,
    installation_lease: Option<AgentInstallationLease>,
}

/// Installs a registry extension if needed. `None` for a local extension.
async fn install(
    entry: &AcpExtensionSettings,
    project: &WeakEntity<Project>,
    cx: &mut AsyncApp,
) -> Result<Option<Installed>> {
    let (id, installed_level) = match &entry.source {
        AcpExtensionSource::Local { .. } => return Ok(None),
        AcpExtensionSource::Incomplete => {
            anyhow::bail!("an ACP extension needs `registry`, or `manifest` and `command`")
        }
        AcpExtensionSource::Registry { id, level } => (id, level),
    };
    let extension = registry_extension(id, cx)
        .await
        .with_context(|| format!("{id} is not in the ACP registry"))?;
    check_level(id, extension.level, *installed_level)?;
    let resolved = project
        .update(cx, |project, cx| {
            install_acp_extension(&extension, entry.env.clone(), project, cx)
        })??
        .await?;
    Ok(Some(Installed {
        level: extension.level,
        command: resolved.command,
        installation_lease: resolved.installation_lease,
    }))
}

/// Installs a registry extension on this machine, whatever the project: extensions run where
/// Zed runs.
pub fn install_acp_extension(
    extension: &RegistryExtension,
    env: HashMap<String, String>,
    project: &Project,
    cx: &mut App,
) -> Result<Task<Result<ResolvedAgentServerCommand>>> {
    let managed_resources = project
        .managed_resources()
        .cloned()
        .context("registry extensions cannot be installed in shared projects")?;
    // In a remote project, the project's environment is the remote host's.
    let environment = if project.is_local() {
        project.environment().clone()
    } else {
        cx.new(|cx| ProjectEnvironment::new(None, WeakEntity::new_invalid(), None, false, cx))
    };
    Ok(install_registry_extension(
        extension,
        env,
        project.fs().clone(),
        cx.http_client(),
        managed_resources,
        environment,
        cx,
    ))
}

/// A registry extension runs only at the level it was installed with, or a lower one.
fn check_level(
    id: &str,
    declared: AcpExtensionLevel,
    installed: Option<AcpExtensionLevel>,
) -> Result<()> {
    anyhow::ensure!(
        installed.is_some_and(|installed| declared <= installed),
        "{id} now declares the {} level, higher than it was installed with",
        Level::from(declared).name()
    );
    Ok(())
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

pub(super) type Lines = BoxStream<'static, io::Result<String>>;
pub(super) type LineSink = Pin<Box<dyn Sink<String, Error = io::Error> + Send>>;

/// What the extensions do that a session's thread shows.
pub(super) enum ThreadEvent {
    /// Bypassed extensions the session was not yet told about, reported on its next prompt.
    Bypassed {
        session_id: String,
        extensions: Vec<String>,
    },
    /// An `act` extension prompted the agent.
    TurnStarted { session_id: String },
    TurnEnded {
        session_id: String,
        stop_reason: Option<String>,
    },
}

/// The client's side of a connection, after the extensions.
pub(super) struct Wrapped {
    pub incoming: Lines,
    pub outgoing: LineSink,
    pub thread_events: mpsc::UnboundedReceiver<ThreadEvent>,
}

/// Puts the enabled extensions between the client and the agent's line streams. The streams
/// returned are the agent's own when no extension is enabled.
pub(super) fn wrap(
    incoming: Lines,
    outgoing: LineSink,
    cwd: Option<PathBuf>,
    agent_id: AgentId,
    project: WeakEntity<Project>,
    debug_log: AcpDebugLog,
    cx: &AsyncApp,
) -> Wrapped {
    let (thread_events_tx, thread_events) = mpsc::unbounded();
    let (entries, runtime): (Vec<_>, _) = cx.update(|cx| {
        let entries = AcpExtensionsSettings::get_global(cx)
            .0
            .iter()
            .filter(|entry| entry.enabled)
            .cloned()
            .collect();
        (entries, port::Runtime::new(cx))
    });
    if entries.is_empty() {
        return Wrapped {
            incoming,
            outgoing,
            thread_events,
        };
    }
    let executor = cx.background_executor().clone();
    let (client_tx, client_rx) = mpsc::unbounded::<String>();
    let (to_client, from_router) = mpsc::unbounded::<io::Result<String>>();
    let (to_host, host_requests) = mpsc::unbounded::<String>();
    let (host_responses_tx, host_responses) = mpsc::unbounded::<String>();
    let instance_agent_id = agent_id.clone();
    cx.spawn({
        let project = project.clone();
        async move |cx| serve_host(host_requests, host_responses_tx, agent_id, project, cx).await
    })
    .detach();
    // The flow waits in the channels while extensions are installed and started. Installing
    // goes through the project's stores, on the foreground; launching reads manifests and
    // creates endpoints, file system work kept off the foreground.
    cx.spawn(async move |cx| {
        let installed = futures::future::join_all(entries.iter().map(|entry| {
            let mut cx = cx.clone();
            let project = &project;
            async move { install(entry, project, &mut cx).await }
        }))
        .await;
        executor
            .clone()
            .spawn(async move {
                let mut pending = Vec::new();
                let mut not_started = Vec::new();
                for (entry, installed) in entries.iter().zip(installed) {
                    let launched = installed.and_then(|installed| {
                        launch(
                            entry,
                            installed,
                            cwd.as_ref(),
                            &instance_agent_id,
                            &debug_log,
                            &runtime,
                            &executor,
                        )
                    });
                    match launched {
                        Ok(instance) => pending.push(instance),
                        Err(error) => {
                            log::warn!("ACP extension not started: {error:#}");
                            not_started.push(NotStarted {
                                name: name(entry),
                                on_failure: entry.on_failure,
                            });
                        }
                    }
                }
                let (instances, not_connected) = connect_all(pending, &executor).await;
                not_started.extend(not_connected);
                let edges = Edges {
                    agent_lines: incoming,
                    agent_sink: outgoing,
                    client_lines: client_rx,
                    to_client,
                    thread_events: thread_events_tx,
                    debug_log,
                    to_host,
                    host_responses,
                };
                run(instances, not_started, edges, executor).await;
            })
            .detach();
    })
    .detach();
    let outgoing = client_tx.sink_map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe));
    Wrapped {
        incoming: from_router.boxed(),
        outgoing: Box::pin(outgoing),
        thread_events,
    }
}

/// A request from an extension to one of the `_zed.dev/` methods Zed offers extensions.
pub struct AcpExtensionHostRequest {
    /// The agent of the extension's connection.
    pub agent_id: AgentId,
    pub project: WeakEntity<Project>,
    /// The method, without its `_zed.dev/` prefix.
    pub method: String,
    pub params: Value,
}

/// Serves a request, or returns `None` for a method Zed does not offer.
type HostHandler = Rc<dyn Fn(AcpExtensionHostRequest, &mut App) -> Option<Task<Result<Value>>>>;

struct GlobalAcpExtensionHost(HostHandler);

impl Global for GlobalAcpExtensionHost {}

/// Sets what serves the methods Zed offers extensions, which lives in a crate above this one.
pub fn set_acp_extension_host(
    handler: impl Fn(AcpExtensionHostRequest, &mut App) -> Option<Task<Result<Value>>> + 'static,
    cx: &mut App,
) {
    cx.set_global(GlobalAcpExtensionHost(Rc::new(handler)));
}

/// Serves the extensions' requests to Zed until the connection ends.
async fn serve_host(
    mut requests: mpsc::UnboundedReceiver<String>,
    responses: mpsc::UnboundedSender<String>,
    agent_id: AgentId,
    project: WeakEntity<Project>,
    cx: &mut AsyncApp,
) {
    while let Some(line) = requests.next().await {
        let Ok(Value::Object(mut message)) = serde_json::from_str(&line) else {
            continue;
        };
        let id = message.remove("id").unwrap_or_default();
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .and_then(|method| method.strip_prefix(router::HOST_METHOD_PREFIX))
            .unwrap_or_default()
            .to_string();
        let request = AcpExtensionHostRequest {
            agent_id: agent_id.clone(),
            project: project.clone(),
            method,
            params: message.remove("params").unwrap_or(Value::Null),
        };
        let task = cx.update(|cx| {
            let host = cx.try_global::<GlobalAcpExtensionHost>()?.0.clone();
            host(request, cx)
        });
        let outcome = match task {
            Some(task) => task.await.map_err(|error| (-32603, format!("{error:#}"))),
            None => Err((-32601, "Method not found".to_string())),
        };
        let response = match outcome {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": message },
            }),
        };
        responses.unbounded_send(response.to_string()).ok();
    }
}

/// How the user knows an extension: its id, or its manifest path when unreadable.
fn name(entry: &AcpExtensionSettings) -> String {
    match &entry.source {
        AcpExtensionSource::Registry { id, .. } => id.clone(),
        AcpExtensionSource::Local { manifest, .. } => read_manifest(manifest)
            .map_or_else(|_| manifest.display().to_string(), |manifest| manifest.id),
        AcpExtensionSource::Incomplete => "an incomplete entry".to_string(),
    }
}

/// Shows the extensions' events in the sessions' threads, until the connection ends.
/// `track_turns`: whether threads track the turns `act` extensions start themselves, for agents
/// that do not report their activity (ACP v1).
pub(super) fn update_threads(
    mut events: mpsc::UnboundedReceiver<ThreadEvent>,
    sessions: Rc<RefCell<HashMap<acp_v2::SessionId, AcpSession>>>,
    track_turns: bool,
    cx: &AsyncApp,
) -> Task<()> {
    cx.spawn(async move |cx| {
        let mut turns = HashMap::<String, oneshot::Sender<acp_v1::StopReason>>::default();
        let thread_of = |session_id: &str| {
            sessions
                .borrow()
                .get(&acp_v2::SessionId::new(session_id))
                .map(|session| session.thread.clone())
        };
        while let Some(event) = events.next().await {
            match event {
                ThreadEvent::Bypassed {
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
                        .ok();
                }
                ThreadEvent::TurnStarted { session_id } => {
                    let Some(thread) = thread_of(&session_id).filter(|_| track_turns) else {
                        continue;
                    };
                    let (sender, receiver) = oneshot::channel();
                    turns.insert(session_id, sender);
                    thread
                        .update(cx, |thread, cx| thread.track_external_turn(receiver, cx))
                        .ok();
                }
                ThreadEvent::TurnEnded {
                    session_id,
                    stop_reason,
                } => {
                    let Some(sender) = turns.remove(&session_id) else {
                        continue;
                    };
                    let stop_reason = stop_reason
                        .and_then(|reason| serde_json::from_value(Value::String(reason)).ok())
                        .unwrap_or(acp_v1::StopReason::EndTurn);
                    sender.send(stop_reason).ok();
                }
            }
        }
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
    on_failure: AcpExtensionOnFailure,
}

/// An instance's process, and the installation it runs from, kept until it is killed.
struct Process {
    _child: OwnedChild,
    _installation_lease: Option<AgentInstallationLease>,
}

/// An instance's environment: the entry's own first, Zed's connection variables on top of it — a
/// settings entry must not point an instance at another connection's port or agent. The agent id
/// is the client's name for the agent of this connection; nothing on the flow carries it.
fn instance_command(
    extension_command: &AgentServerCommand,
    cwd: Option<&PathBuf>,
    agent_id: &AgentId,
    port: &OsString,
) -> std::process::Command {
    let builder = ShellBuilder::new(&Shell::System, cfg!(windows))
        .non_interactive()
        .literal_args();
    let path = extension_command.path.display().to_string();
    let mut command = builder.build_std_command(Some(path), &extension_command.args);
    command.envs(extension_command.env.clone().unwrap_or_default());
    command.env("ACP_EXTENSION_AGENT_PORT", port);
    command.env("ACP_EXTENSION_AGENT_ID", agent_id.as_ref());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command
}

/// Starts a local extension, or a registry one once `installed`.
fn launch(
    entry: &AcpExtensionSettings,
    installed: Option<Installed>,
    cwd: Option<&PathBuf>,
    agent_id: &AgentId,
    debug_log: &AcpDebugLog,
    runtime: &port::Runtime,
    executor: &BackgroundExecutor,
) -> Result<Pending> {
    let (id, level, extension_command, installation_lease) = match (&entry.source, installed) {
        (
            AcpExtensionSource::Local {
                manifest,
                command,
                args,
            },
            _,
        ) => {
            let manifest = read_manifest(manifest)?;
            let command = AgentServerCommand {
                path: command.clone(),
                args: args.clone(),
                env: Some(entry.env.clone()),
            };
            (manifest.id, manifest.level, command, None)
        }
        (AcpExtensionSource::Registry { id, .. }, Some(installed)) => (
            id.clone(),
            installed.level,
            installed.command,
            installed.installation_lease,
        ),
        _ => anyhow::bail!("{} is not installed", name(entry)),
    };
    let level = Level::from(level);
    let endpoint = port::Endpoint::new(runtime)?;
    let path = extension_command.path.display().to_string();
    let command = instance_command(&extension_command, cwd, agent_id, &endpoint.path());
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
        on_failure: entry.on_failure,
    })
}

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
    on_failure: AcpExtensionOnFailure,
}

/// An extension left out of the connection.
struct NotStarted {
    name: String,
    on_failure: AcpExtensionOnFailure,
}

/// Waits for every instance to connect to its agent port, before the first message.
/// Instances that do not connect in time are left out, and returned.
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
                    on_failure: pending.on_failure,
                },
                pending.stdout,
                connection.lines,
            )),
            Err(error) => {
                log::warn!("ACP extension {} not started: {error:#}", pending.id);
                Err(NotStarted {
                    name: pending.id,
                    on_failure: pending.on_failure,
                })
            }
        }
    });
    let mut instances = Vec::new();
    let mut not_connected = Vec::new();
    for connection in futures::future::join_all(connections).await {
        match connection {
            Ok(instance) => instances.push(instance),
            Err(extension) => not_connected.push(extension),
        }
    }
    (instances, not_connected)
}

enum Event {
    /// A line from an instance's port, or `None` once the port is closed.
    Instance(usize, Port, Option<String>),
    Tick,
}

/// The agent's and the client's ends of a connection, as the router sees them.
struct Edges {
    agent_lines: Lines,
    agent_sink: LineSink,
    client_lines: mpsc::UnboundedReceiver<String>,
    to_client: mpsc::UnboundedSender<io::Result<String>>,
    thread_events: mpsc::UnboundedSender<ThreadEvent>,
    debug_log: AcpDebugLog,
    /// Requests to the methods Zed offers extensions, and Zed's responses.
    to_host: mpsc::UnboundedSender<String>,
    host_responses: mpsc::UnboundedReceiver<String>,
}

struct Connection {
    router: Router,
    instances: Vec<Instance>,
    to_client: mpsc::UnboundedSender<io::Result<String>>,
    /// `None` once the client is done: the agent's input is then closed.
    to_agent: Option<mpsc::UnboundedSender<String>>,
    to_host: mpsc::UnboundedSender<String>,
    thread_events: mpsc::UnboundedSender<ThreadEvent>,
    /// Why the connection closes: an extension that closes it on failure failed.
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
                    self.to_host.unbounded_send(line).ok();
                }
                Output::ToAgent(line) => {
                    if let Some(to_agent) = &self.to_agent {
                        to_agent.unbounded_send(line).ok();
                    }
                }
                Output::ToInstance { index, port, line } => {
                    let Some(instance) = self.instances.get(index) else {
                        continue;
                    };
                    let Some(writer) = &instance.writers[port as usize] else {
                        continue;
                    };
                    if instance.queued.fetch_add(line.len(), Ordering::Relaxed) > MAX_QUEUED_BYTES {
                        queue.extend(self.fail(index, "fell behind", now));
                        continue;
                    }
                    writer.unbounded_send(line).ok();
                }
                Output::Bypassed {
                    session_id,
                    extensions,
                } => {
                    if let Value::String(session_id) = session_id {
                        let event = ThreadEvent::Bypassed {
                            session_id,
                            extensions,
                        };
                        self.thread_events.unbounded_send(event).ok();
                    }
                }
                Output::TurnStarted { session_id } => {
                    if let Value::String(session_id) = session_id {
                        let event = ThreadEvent::TurnStarted { session_id };
                        self.thread_events.unbounded_send(event).ok();
                    }
                }
                Output::TurnEnded {
                    session_id,
                    stop_reason,
                } => {
                    if let Value::String(session_id) = session_id {
                        let event = ThreadEvent::TurnEnded {
                            session_id,
                            stop_reason,
                        };
                        self.thread_events.unbounded_send(event).ok();
                    }
                }
            }
        }
    }

    /// Stops writing to an instance and kills it, then closes the connection or bypasses the
    /// instance, as its settings say. Returns what the router emits for a bypassed instance:
    /// errors for the requests it held.
    fn fail(&mut self, index: usize, reason: &str, now: Instant) -> Vec<Output> {
        if !self.router.is_alive(index) {
            return Vec::new();
        }
        let Some(instance) = self.instances.get_mut(index) else {
            return Vec::new();
        };
        instance.writers = [None, None];
        instance.process = None;
        if instance.on_failure == AcpExtensionOnFailure::Close {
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
        thread_events,
        debug_log,
        to_host,
        mut host_responses,
    } = edges;

    // Each port yields its lines, then `None` once closed. The output of `read` instances is
    // discarded by the router, but still read so that they never block on a full pipe.
    let mut events = futures::stream::SelectAll::new();
    let mut running = Vec::new();
    for (index, (instance, stdout, agent_port)) in instances.into_iter().enumerate() {
        for (port, lines) in [(Port::Client, stdout), (Port::Agent, agent_port)] {
            let closed =
                futures::stream::once(futures::future::ready(Event::Instance(index, port, None)));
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

    let mut router = Router::new(
        running
            .iter()
            .map(|instance| (instance.id.clone(), instance.level, instance.stall_timeout))
            .collect(),
    );
    let closing = not_started
        .iter()
        .find(|extension| extension.on_failure == AcpExtensionOnFailure::Close)
        .map(|extension| format!("{} did not start", extension.name));
    for extension in not_started {
        router.not_started(extension.name);
    }
    let mut connection = Connection {
        router,
        instances: running,
        to_client,
        to_agent: Some(to_agent),
        to_host,
        thread_events,
        closing,
    };
    let mut agent_lines = agent_lines.fuse();
    while connection.closing.is_none() {
        let now = executor.now();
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
            // Zed answers the extensions' requests to it as the client would.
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
    // Returning closes both ends: the agent's input, which stops it, and the client's input.
    // The reason goes where Zed reports an agent's exit: its trailing stderr.
    if let Some(reason) = connection.closing {
        let message = format!("ACP extension {reason}: connection closed");
        log::error!("{message}");
        debug_log.record_line(AcpDebugMessageDirection::Stderr, &message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use serde_json::{Value, json};

    fn request(id: u64) -> String {
        json!({ "jsonrpc": "2.0", "id": id, "method": "session/new", "params": {} }).to_string()
    }

    fn response(id: u64) -> String {
        json!({ "jsonrpc": "2.0", "id": id, "result": {} }).to_string()
    }

    fn prompt(id: u64) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": { "sessionId": "s", "prompt": [] },
        })
        .to_string()
    }

    /// The far side of an instance's two ports.
    struct FakeInstance {
        client_in: mpsc::UnboundedReceiver<String>,
        agent_in: mpsc::UnboundedReceiver<String>,
        client_out: mpsc::UnboundedSender<io::Result<String>>,
        agent_out: mpsc::UnboundedSender<io::Result<String>>,
    }

    fn fake_instance(level: Level, queued: usize) -> ((Instance, Lines, Lines), FakeInstance) {
        let (client_writer, client_in) = mpsc::unbounded();
        let (agent_writer, agent_in) = mpsc::unbounded();
        let (client_out, client_lines) = mpsc::unbounded();
        let (agent_out, agent_lines) = mpsc::unbounded();
        let instance = Instance {
            id: "test".into(),
            level,
            process: None,
            writers: [Some(client_writer), Some(agent_writer)],
            queued: Arc::new(AtomicUsize::new(queued)),
            stall_timeout: STALL_TIMEOUT,
            on_failure: AcpExtensionOnFailure::Bypass,
        };
        (
            (instance, client_lines.boxed(), agent_lines.boxed()),
            FakeInstance {
                client_in,
                agent_in,
                client_out,
                agent_out,
            },
        )
    }

    /// The client's and the agent's ends of a connection routed through `instances`.
    struct TestEdges {
        client: mpsc::UnboundedSender<String>,
        from_router: mpsc::UnboundedReceiver<io::Result<String>>,
        agent: mpsc::UnboundedSender<io::Result<String>>,
        agent_in: mpsc::UnboundedReceiver<String>,
        thread_events: mpsc::UnboundedReceiver<ThreadEvent>,
        debug_log: AcpDebugLog,
        host_requests: mpsc::UnboundedReceiver<String>,
        host: mpsc::UnboundedSender<String>,
        _routing: Task<()>,
    }

    fn connect(
        instances: Vec<(Instance, Lines, Lines)>,
        not_started: Vec<NotStarted>,
        cx: &TestAppContext,
    ) -> TestEdges {
        let executor = cx.executor();
        let (agent, agent_lines) = mpsc::unbounded();
        let (agent_sink, agent_in) = mpsc::unbounded::<String>();
        let agent_sink = agent_sink.sink_map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe));
        let (client, client_lines) = mpsc::unbounded();
        let (to_client, from_router) = mpsc::unbounded();
        let (thread_events_tx, thread_events) = mpsc::unbounded();
        let debug_log = AcpDebugLog::default();
        let (to_host, host_requests) = mpsc::unbounded();
        let (host, host_responses) = mpsc::unbounded();
        let edges = Edges {
            agent_lines: agent_lines.boxed(),
            agent_sink: Box::pin(agent_sink),
            client_lines,
            to_client,
            thread_events: thread_events_tx,
            debug_log: debug_log.clone(),
            to_host,
            host_responses,
        };
        TestEdges {
            client,
            from_router,
            agent,
            agent_in,
            thread_events,
            debug_log,
            host_requests,
            host,
            _routing: executor.spawn(run(instances, not_started, edges, executor.clone())),
        }
    }

    #[gpui::test]
    async fn a_tap_sees_both_directions_and_is_bypassed_when_it_exits(cx: &mut TestAppContext) {
        let (instance, mut fake) = fake_instance(Level::Read, 0);
        let mut edges = connect(vec![instance], Vec::new(), cx);

        edges.client.unbounded_send(request(1)).unwrap();
        assert_eq!(edges.agent_in.next().await, Some(request(1)));
        assert_eq!(fake.client_in.next().await, Some(request(1)));
        edges.agent.unbounded_send(Ok("reply".into())).unwrap();
        assert_eq!(
            edges.from_router.next().await.unwrap().unwrap(),
            "reply".to_string()
        );
        assert_eq!(fake.agent_in.next().await, Some("reply".into()));

        // What the tap writes is discarded.
        fake.agent_out.unbounded_send(Ok(request(9))).unwrap();
        cx.run_until_parked();
        assert!(edges.agent_in.try_recv().is_err());

        drop(fake.client_out);
        drop(fake.agent_out);
        cx.run_until_parked();
        edges.client.unbounded_send(prompt(2)).unwrap();
        assert_eq!(edges.agent_in.next().await, Some(prompt(2)));
        let Some(ThreadEvent::Bypassed {
            session_id,
            extensions,
        }) = edges.thread_events.next().await
        else {
            panic!("expected a bypass");
        };
        assert_eq!(session_id, "s");
        assert_eq!(extensions, vec!["test".to_string()]);
        assert_eq!(fake.client_in.next().await, None);
    }

    #[gpui::test]
    async fn an_interceptor_relays_the_flow_and_its_held_requests_are_answered_when_it_exits(
        cx: &mut TestAppContext,
    ) {
        let (instance, mut fake) = fake_instance(Level::Intercept, 0);
        let mut edges = connect(vec![instance], Vec::new(), cx);

        edges.client.unbounded_send(request(1)).unwrap();
        assert_eq!(fake.client_in.next().await, Some(request(1)));
        fake.agent_out.unbounded_send(Ok(request(1))).unwrap();
        assert_eq!(edges.agent_in.next().await, Some(request(1)));
        edges.agent.unbounded_send(Ok(response(1))).unwrap();
        assert_eq!(fake.agent_in.next().await, Some(response(1)));
        fake.client_out.unbounded_send(Ok(response(1))).unwrap();
        assert_eq!(
            edges.from_router.next().await.unwrap().unwrap(),
            response(1)
        );

        // The instance exits while it holds request 2: the client still gets an answer.
        edges.client.unbounded_send(request(2)).unwrap();
        assert_eq!(fake.client_in.next().await, Some(request(2)));
        drop(fake.client_out);
        drop(fake.agent_out);
        let answer = edges.from_router.next().await.unwrap().unwrap();
        let answer: Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer["id"], 2);
        assert!(answer.get("error").is_some());

        // From then on, the flow goes straight to the agent.
        edges.client.unbounded_send(request(3)).unwrap();
        assert_eq!(edges.agent_in.next().await, Some(request(3)));
    }

    #[gpui::test]
    async fn an_interceptor_that_holds_a_request_too_long_is_bypassed(cx: &mut TestAppContext) {
        let (instance, mut fake) = fake_instance(Level::Intercept, 0);
        let mut edges = connect(vec![instance], Vec::new(), cx);

        edges.client.unbounded_send(request(1)).unwrap();
        assert_eq!(fake.client_in.next().await, Some(request(1)));
        cx.executor().advance_clock(STALL_TIMEOUT * 2);
        let answer = edges.from_router.next().await.unwrap().unwrap();
        let answer: Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer["id"], 1);
        assert!(answer.get("error").is_some());
    }

    #[gpui::test]
    async fn an_instance_that_falls_behind_is_bypassed(cx: &mut TestAppContext) {
        let (instance, mut fake) = fake_instance(Level::Read, MAX_QUEUED_BYTES + 1);
        let mut edges = connect(vec![instance], Vec::new(), cx);

        edges.client.unbounded_send(request(1)).unwrap();
        assert_eq!(edges.agent_in.next().await, Some(request(1)));
        cx.run_until_parked();
        // Bypassing drops the writers: the instance receives nothing more.
        assert_eq!(fake.client_in.next().await, None);
    }

    #[gpui::test]
    async fn extensions_that_never_started_are_reported(cx: &mut TestAppContext) {
        let missing = NotStarted {
            name: "missing".into(),
            on_failure: AcpExtensionOnFailure::Bypass,
        };
        let mut edges = connect(Vec::new(), vec![missing], cx);

        edges.client.unbounded_send(prompt(1)).unwrap();
        assert_eq!(edges.agent_in.next().await, Some(prompt(1)));
        let Some(ThreadEvent::Bypassed { extensions, .. }) = edges.thread_events.next().await
        else {
            panic!("expected a bypass");
        };
        assert_eq!(extensions, vec!["missing".to_string()]);
    }

    #[gpui::test]
    async fn an_instance_that_closes_on_failure_closes_the_connection_when_it_exits(
        cx: &mut TestAppContext,
    ) {
        let (mut instance, fake) = fake_instance(Level::Intercept, 0);
        instance.0.on_failure = AcpExtensionOnFailure::Close;
        let mut edges = connect(vec![instance], Vec::new(), cx);

        edges.client.unbounded_send(request(1)).unwrap();
        drop(fake);
        assert!(edges.from_router.next().await.is_none());
        assert_eq!(edges.agent_in.next().await, None);
        assert_eq!(
            edges.debug_log.trailing_stderr().as_deref(),
            Some("ACP extension test exited: connection closed")
        );
    }

    #[gpui::test]
    async fn an_extension_that_closes_on_failure_closes_the_connection_when_it_never_starts(
        cx: &mut TestAppContext,
    ) {
        let (instance, _fake) = fake_instance(Level::Read, 0);
        let missing = NotStarted {
            name: "missing".into(),
            on_failure: AcpExtensionOnFailure::Close,
        };
        let mut edges = connect(vec![instance], vec![missing], cx);

        edges.client.unbounded_send(request(1)).ok();
        assert!(edges.from_router.next().await.is_none());
        assert_eq!(edges.agent_in.next().await, None);
        assert_eq!(
            edges.debug_log.trailing_stderr().as_deref(),
            Some("ACP extension missing did not start: connection closed")
        );
    }

    #[gpui::test]
    async fn zed_answers_an_extensions_request_to_it(cx: &mut TestAppContext) {
        let (instance, mut fake) = fake_instance(Level::Act, 0);
        let mut edges = connect(vec![instance], Vec::new(), cx);
        let (requests, host_requests) = mpsc::unbounded();
        let (responses, mut host_responses) = mpsc::unbounded();
        cx.update(|cx| {
            set_acp_extension_host(
                |request, _| {
                    (request.method == "list_threads")
                        .then(|| Task::ready(Ok(json!({ "threads": [] }))))
                },
                cx,
            )
        });
        let project = WeakEntity::new_invalid();
        cx.spawn(async move |mut cx| {
            serve_host(
                host_requests,
                responses,
                AgentId::new("agent"),
                project,
                &mut cx,
            )
            .await
        })
        .detach();

        let request = |id: u64, method: &str| {
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": {} }).to_string()
        };
        fake.client_out
            .unbounded_send(Ok(request(1, "_zed.dev/list_threads")))
            .unwrap();
        requests
            .unbounded_send(edges.host_requests.next().await.unwrap())
            .unwrap();
        edges
            .host
            .unbounded_send(host_responses.next().await.unwrap())
            .unwrap();
        let answer: Value = serde_json::from_str(&fake.client_in.next().await.unwrap()).unwrap();
        assert_eq!(
            answer,
            json!({ "jsonrpc": "2.0", "id": 1, "result": { "threads": [] } })
        );

        requests
            .unbounded_send(request(2, "_zed.dev/unknown"))
            .unwrap();
        let answer: Value = serde_json::from_str(&host_responses.next().await.unwrap()).unwrap();
        assert_eq!(answer["error"]["code"], -32601);
    }

    #[test]
    fn an_instance_starts_with_its_agent_port_and_id() {
        let command = instance_command(
            &AgentServerCommand {
                path: PathBuf::from("node"),
                args: vec!["extension.js".into()],
                env: Some(HashMap::from_iter([(
                    "ZRA_LANG".to_string(),
                    "fr".to_string(),
                )])),
            },
            None,
            &AgentId::new("claude-acp"),
            &OsString::from("/run/acp-ext/agent.sock"),
        );
        let given: HashMap<String, Option<String>> = command
            .get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(
            given
                .get("ACP_EXTENSION_AGENT_ID")
                .and_then(|value| value.as_deref()),
            Some("claude-acp"),
            "the agent of this connection"
        );
        assert_eq!(
            given
                .get("ACP_EXTENSION_AGENT_PORT")
                .and_then(|value| value.as_deref()),
            Some("/run/acp-ext/agent.sock"),
            "where the instance connects"
        );
        assert_eq!(
            given.get("ZRA_LANG").and_then(|value| value.as_deref()),
            Some("fr"),
            "the entry's own env goes through"
        );
    }

    #[test]
    fn a_registry_extension_runs_only_at_its_installed_level_or_lower() {
        use AcpExtensionLevel::*;
        assert!(check_level("x", Read, Some(Act)).is_ok());
        assert!(check_level("x", Act, Some(Act)).is_ok());
        assert!(check_level("x", Intercept, Some(Act)).is_err());
        assert!(check_level("x", Read, None).is_err());
    }

    #[test]
    fn entries_are_registry_local_or_incomplete() {
        let content: settings::SettingsContent = serde_json::from_value(json!({
            "acp_extensions": [
                { "registry": "trace", "level": "read" },
                { "manifest": "/trace/acp-extension.json", "command": "trace" },
                { "manifest": "/trace/acp-extension.json" },
            ]
        }))
        .unwrap();
        let sources: Vec<_> = AcpExtensionsSettings::from_settings(&content)
            .0
            .into_iter()
            .map(|entry| entry.source)
            .collect();
        assert_eq!(
            sources,
            [
                AcpExtensionSource::Registry {
                    id: "trace".into(),
                    level: Some(AcpExtensionLevel::Read),
                },
                AcpExtensionSource::Local {
                    manifest: "/trace/acp-extension.json".into(),
                    command: "trace".into(),
                    args: Vec::new(),
                },
                AcpExtensionSource::Incomplete,
            ]
        );
    }
}

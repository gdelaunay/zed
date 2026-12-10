//! ACP extensions: programs placed in front of every external agent, which observe (`read`) or
//! intercept (`intercept`) its ACP flow, using ACP only. Declared in the `acp_extensions` user
//! setting; listing an extension there is the user's consent to its declared level.
//!
//! For each connection, every enabled extension gets its own instance. Its client port is its
//! standard I/O; its agent port is a local endpoint whose path it reads in
//! `ACP_EXTENSION_AGENT_PORT`. The flow never depends on an extension: one that fails to start,
//! exits, stalls or falls behind is bypassed.

mod port;
mod router;

use super::debug_log::{AcpDebugLog, AcpDebugMessageDirection};
use super::transport::OwnedChild;
use anyhow::{Context as _, Result};
use collections::HashMap;
use futures::{
    AsyncBufReadExt as _, AsyncWriteExt as _, Sink, SinkExt as _, StreamExt as _, channel::mpsc,
    io::BufReader, stream::BoxStream,
};
use gpui::{AsyncApp, BackgroundExecutor};
use router::{Level, Output, Port, Router};
use serde::Deserialize;
use settings::{RegisterSetting, Settings};
use std::{
    io,
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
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
/// Data waiting to be written to an instance beyond which it counts as stalled.
const MAX_QUEUED_BYTES: usize = 16 << 20;

#[derive(Clone, Debug, Default, RegisterSetting)]
pub struct AcpExtensionsSettings(pub Vec<AcpExtensionSettings>);

#[derive(Clone, Debug)]
pub struct AcpExtensionSettings {
    pub manifest: PathBuf,
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub enabled: bool,
    pub stall_timeout: Duration,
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
                    manifest: entry.manifest,
                    command: entry.command,
                    args: entry.args,
                    env: entry.env,
                    enabled: entry.enabled.unwrap_or(true),
                    stall_timeout: entry
                        .stall_timeout
                        .map_or(STALL_TIMEOUT, Duration::from_secs),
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
    let level = match manifest.level.as_str() {
        "read" => Level::Read,
        "intercept" => Level::Intercept,
        "act" => anyhow::bail!("{}: level act is not supported yet", manifest.id),
        other => anyhow::bail!("{}: unknown level {other}", manifest.id),
    };
    Ok((manifest.id, level))
}

pub(super) type Lines = BoxStream<'static, io::Result<String>>;
pub(super) type LineSink = Pin<Box<dyn Sink<String, Error = io::Error> + Send>>;

/// Puts the enabled extensions between the client and the agent's line streams. Returns the
/// streams the client uses; they are the agent's own when no extension is enabled.
pub(super) fn wrap(
    incoming: Lines,
    outgoing: LineSink,
    cwd: Option<PathBuf>,
    debug_log: AcpDebugLog,
    cx: &AsyncApp,
) -> (Lines, LineSink) {
    let entries: Vec<_> = cx.update(|cx| {
        AcpExtensionsSettings::get_global(cx)
            .0
            .iter()
            .filter(|entry| entry.enabled)
            .cloned()
            .collect()
    });
    if entries.is_empty() {
        return (incoming, outgoing);
    }
    let executor = cx.background_executor().clone();
    let pending: Vec<_> = entries
        .iter()
        .filter_map(|entry| {
            launch(entry, cwd.as_ref(), &debug_log, &executor, cx)
                .map_err(|error| log::warn!("ACP extension not started: {error:#}"))
                .ok()
        })
        .collect();

    let (client_tx, client_rx) = mpsc::unbounded::<String>();
    let (to_client, from_router) = mpsc::unbounded::<io::Result<String>>();
    executor
        .spawn({
            let executor = executor.clone();
            async move {
                let instances = connect_all(pending, &executor).await;
                run(
                    instances, incoming, outgoing, client_rx, to_client, executor,
                )
                .await;
            }
        })
        .detach();
    let outgoing = client_tx.sink_map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe));
    (from_router.boxed(), Box::pin(outgoing))
}

/// An instance started, waiting for it to connect to its agent port.
struct Pending {
    id: String,
    level: Level,
    child: OwnedChild,
    stdin: mpsc::UnboundedSender<String>,
    stdout: Lines,
    endpoint: port::Endpoint,
    queued: Arc<AtomicUsize>,
    stall_timeout: Duration,
}

fn launch(
    entry: &AcpExtensionSettings,
    cwd: Option<&PathBuf>,
    debug_log: &AcpDebugLog,
    executor: &BackgroundExecutor,
    cx: &AsyncApp,
) -> Result<Pending> {
    let (id, level) = read_manifest(&entry.manifest)?;
    let endpoint = port::Endpoint::new(cx)?;
    let builder = ShellBuilder::new(&Shell::System, cfg!(windows))
        .non_interactive()
        .literal_args();
    let mut command =
        builder.build_std_command(Some(entry.command.display().to_string()), &entry.args);
    command.envs(&entry.env);
    command.env("ACP_EXTENSION_AGENT_PORT", endpoint.path());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let mut child = Child::spawn(command, Stdio::piped(), Stdio::piped(), Stdio::piped())
        .with_context(|| format!("{id}: cannot start {}", entry.command.display()))?;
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
        child: OwnedChild(child),
        stdin: stdin_tx,
        stdout: BufReader::new(stdout).lines().boxed(),
        endpoint,
        queued,
        stall_timeout: entry.stall_timeout,
    })
}

/// A running instance.
struct Instance {
    id: String,
    level: Level,
    /// Killed when the instance is bypassed, or with the connection.
    child: Option<OwnedChild>,
    /// Writers to the client port and the agent port.
    writers: [Option<mpsc::UnboundedSender<String>>; 2],
    /// Bytes sent to the writers and not written yet.
    queued: Arc<AtomicUsize>,
    stall_timeout: Duration,
}

/// Waits for every instance to connect to its agent port, before the first message (§9.2).
/// Instances that do not connect in time are left out.
async fn connect_all(
    pending: Vec<Pending>,
    executor: &BackgroundExecutor,
) -> Vec<(Instance, Lines, Lines)> {
    let connections = pending.into_iter().map(|pending| async move {
        let connection = pending
            .endpoint
            .accept(CONNECT_TIMEOUT, pending.queued.clone(), executor)
            .await;
        match connection {
            Ok(connection) => Some((
                Instance {
                    id: pending.id,
                    level: pending.level,
                    child: Some(pending.child),
                    writers: [Some(pending.stdin), Some(connection.writer)],
                    queued: pending.queued,
                    stall_timeout: pending.stall_timeout,
                },
                pending.stdout,
                connection.lines,
            )),
            Err(error) => {
                log::warn!("ACP extension {} not started: {error:#}", pending.id);
                None
            }
        }
    });
    futures::future::join_all(connections)
        .await
        .into_iter()
        .flatten()
        .collect()
}

enum Event {
    /// A line from an instance's port, or `None` once the port is closed.
    Instance(usize, Port, Option<String>),
    Tick,
}

struct Connection {
    router: Router,
    instances: Vec<Instance>,
    to_client: mpsc::UnboundedSender<io::Result<String>>,
    /// `None` once the client is done: the agent's input is then closed.
    to_agent: Option<mpsc::UnboundedSender<String>>,
}

impl Connection {
    fn dispatch(&mut self, outputs: Vec<Output>, now: Instant) {
        let mut queue = std::collections::VecDeque::from(outputs);
        while let Some(output) = queue.pop_front() {
            match output {
                Output::ToClient(line) => {
                    self.to_client.unbounded_send(Ok(line)).ok();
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
        log::warn!("ACP extension {} bypassed: {reason}", instance.id);
        instance.writers = [None, None];
        instance.child = None;
        self.router.fail(index, now)
    }
}

/// Routes the flow until the agent's output ends.
async fn run(
    instances: Vec<(Instance, Lines, Lines)>,
    agent_lines: Lines,
    mut agent_sink: LineSink,
    mut client_lines: mpsc::UnboundedReceiver<String>,
    to_client: mpsc::UnboundedSender<io::Result<String>>,
    executor: BackgroundExecutor,
) {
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
    };
    let mut agent_lines = agent_lines.fuse();
    loop {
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
}

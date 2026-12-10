//! The agent port of an instance: a local endpoint the instance connects to once, reachable by
//! the current user only. A Unix domain socket in a private directory, or a named pipe on Windows.

use anyhow::Result;
use futures::{FutureExt as _, StreamExt as _, channel::mpsc, stream::BoxStream};
use gpui::BackgroundExecutor;
use std::{
    ffi::OsString,
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

/// Lines read from the port, and a sender whose lines are written to it.
pub(super) struct Connection {
    pub lines: BoxStream<'static, io::Result<String>>,
    pub writer: mpsc::UnboundedSender<String>,
}

#[cfg(unix)]
pub(super) struct Endpoint {
    listener: net::async_net::UnixListener,
    path: std::path::PathBuf,
    dir: tempfile::TempDir,
}

#[cfg(unix)]
impl Endpoint {
    pub fn new(_cx: &gpui::AsyncApp) -> Result<Self> {
        // The directory is created with mode 0700: only the current user reaches the socket.
        let dir = tempfile::Builder::new().prefix("acp-ext-").tempdir()?;
        let path = dir.path().join("agent.sock");
        let listener = net::async_net::UnixListener::bind(&path)?;
        Ok(Self {
            listener,
            path,
            dir,
        })
    }

    pub fn path(&self) -> OsString {
        self.path.clone().into_os_string()
    }

    /// Waits for the instance to connect. Only one connection is accepted.
    /// `queued` counts the bytes sent to the writer and not written yet.
    pub async fn accept(
        self,
        timeout: Duration,
        queued: Arc<AtomicUsize>,
        executor: &BackgroundExecutor,
    ) -> Result<Connection> {
        use futures::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _};

        let stream = futures::select_biased! {
            result = self.listener.accept().fuse() => result?.0,
            _ = executor.timer(timeout).fuse() => anyhow::bail!("did not connect to its agent port"),
        };
        drop(self.dir);
        let (reader, mut writer) = stream.split();
        let (tx, mut rx) = mpsc::unbounded::<String>();
        executor
            .spawn(async move {
                while let Some(line) = rx.next().await {
                    let written = writer.write_all(format!("{line}\n").as_bytes()).await;
                    queued.fetch_sub(line.len(), Ordering::Relaxed);
                    if written.is_err() {
                        break;
                    }
                }
            })
            .detach();
        Ok(Connection {
            lines: futures::io::BufReader::new(reader).lines().boxed(),
            writer: tx,
        })
    }
}

#[cfg(windows)]
pub(super) struct Endpoint {
    path: String,
    server: tokio::net::windows::named_pipe::NamedPipeServer,
    tokio: tokio::runtime::Handle,
}

#[cfg(windows)]
impl Endpoint {
    pub fn new(cx: &gpui::AsyncApp) -> Result<Self> {
        let tokio = cx.update(|cx| gpui_tokio::Tokio::handle(cx));
        let path = format!(r"\\.\pipe\acp-ext-{}", uuid::Uuid::new_v4());
        let server = {
            let _runtime = tokio.enter();
            create_pipe(&path)?
        };
        Ok(Self {
            path,
            server,
            tokio,
        })
    }

    pub fn path(&self) -> OsString {
        self.path.clone().into()
    }

    /// Waits for the instance to connect. Only one connection is accepted.
    /// `queued` counts the bytes sent to the writer and not written yet.
    pub async fn accept(
        self,
        timeout: Duration,
        queued: Arc<AtomicUsize>,
        executor: &BackgroundExecutor,
    ) -> Result<Connection> {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

        futures::select_biased! {
            result = self.server.connect().fuse() => result?,
            _ = executor.timer(timeout).fuse() => anyhow::bail!("did not connect to its agent port"),
        };
        // The pipe is driven by tokio: lines cross over through channels.
        let (reader, mut writer) = tokio::io::split(self.server);
        let (lines_tx, lines_rx) = mpsc::unbounded::<io::Result<String>>();
        self.tokio.spawn(async move {
            let mut lines = tokio::io::BufReader::new(reader).lines();
            while let Some(line) = lines.next_line().await.transpose() {
                let failed = line.is_err();
                if lines_tx.unbounded_send(line).is_err() || failed {
                    break;
                }
            }
        });
        let (tx, mut rx) = mpsc::unbounded::<String>();
        self.tokio.spawn(async move {
            while let Some(line) = rx.next().await {
                let written = writer.write_all(format!("{line}\n").as_bytes()).await;
                queued.fetch_sub(line.len(), Ordering::Relaxed);
                if written.is_err() {
                    break;
                }
            }
        });
        Ok(Connection {
            lines: lines_rx.boxed(),
            writer: tx,
        })
    }
}

/// A single-instance local pipe whose DACL grants access to its owner only: the default one
/// lets everyone read.
#[cfg(windows)]
fn create_pipe(path: &str) -> Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use windows::{
        Win32::{
            Foundation::{HLOCAL, LocalFree},
            Security::{
                Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
                },
                PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
            },
        },
        core::w,
    };

    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // P: protected, no inherited ACE. One ACE: generic all for the owner (OW), the current user.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("D:P(A;;GA;;;OW)"),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?
    };
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let server = unsafe {
        tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .max_instances(1)
            .create_with_security_attributes_raw(path, (&raw mut attributes).cast())
    };
    unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    Ok(server?)
}

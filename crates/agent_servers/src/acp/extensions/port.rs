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

/// What creating an endpoint needs, taken on the foreground so that endpoints can be created on
/// a background thread.
#[derive(Clone)]
pub(super) struct Runtime {
    /// Named pipes are driven by tokio: smol cannot wait on them.
    #[cfg(windows)]
    tokio: tokio::runtime::Handle,
}

impl Runtime {
    pub fn new(_cx: &gpui::App) -> Self {
        Self {
            #[cfg(windows)]
            tokio: gpui_tokio::Tokio::handle(_cx),
        }
    }
}

#[cfg(unix)]
pub(super) struct Endpoint {
    listener: net::async_net::UnixListener,
    path: std::path::PathBuf,
    dir: tempfile::TempDir,
}

#[cfg(unix)]
impl Endpoint {
    pub fn new(_runtime: &Runtime) -> Result<Self> {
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
    pub fn new(runtime: &Runtime) -> Result<Self> {
        let tokio = runtime.tokio.clone();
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
    // SAFETY: the SDDL string is a valid static wide string, and `descriptor` is a valid out
    // pointer; on success the descriptor is allocated by the system and freed below.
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
    // SAFETY: `attributes` and the descriptor it points to are alive for the whole call, which
    // copies the security descriptor into the pipe object.
    let server = unsafe {
        tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .max_instances(1)
            .create_with_security_attributes_raw(path, (&raw mut attributes).cast())
    };
    // SAFETY: the descriptor was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`,
    // is no longer used, and is freed once, on every path past its creation.
    unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    Ok(server?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use std::io::{BufRead as _, Write as _};

    fn runtime(cx: &mut TestAppContext) -> Runtime {
        cx.update(|cx| {
            #[cfg(windows)]
            gpui_tokio::init(cx);
            Runtime::new(cx)
        })
    }

    /// Connects the way an extension does, with blocking I/O.
    fn connect(path: &OsString) -> io::Result<impl io::Read + io::Write> {
        #[cfg(unix)]
        return std::os::unix::net::UnixStream::connect(path);
        #[cfg(windows)]
        return std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path);
    }

    #[gpui::test]
    async fn the_port_carries_lines_both_ways(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let endpoint = Endpoint::new(&runtime(cx)).expect("create endpoint");
        let path = endpoint.path();
        let (done, received) = futures::channel::oneshot::channel();
        let extension = std::thread::spawn(move || {
            let mut stream = connect(&path).expect("connect");
            stream.write_all(b"from extension\n").expect("write");
            let mut reader = std::io::BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).expect("read");
            done.send(line).ok();
        });

        let queued = Arc::new(AtomicUsize::new("from zed".len()));
        let executor = cx.executor();
        let mut connection = endpoint
            .accept(Duration::from_secs(10), queued.clone(), &executor)
            .await
            .expect("accept");
        let line = connection
            .lines
            .next()
            .await
            .expect("a line")
            .expect("read");
        assert_eq!(line, "from extension");
        connection
            .writer
            .unbounded_send("from zed".to_string())
            .expect("send");
        // Await the line instead of joining: on Unix the writer runs on the test's executor,
        // which a blocking join would stall.
        let received = received.await.expect("extension answered");
        assert_eq!(received, "from zed\n");
        extension.join().expect("extension thread");
        assert_eq!(queued.load(Ordering::Relaxed), 0);
    }

    #[gpui::test]
    async fn an_instance_that_does_not_connect_times_out(cx: &mut TestAppContext) {
        let endpoint = Endpoint::new(&runtime(cx)).expect("create endpoint");
        let executor = cx.executor();
        let accept = executor.spawn({
            let executor = executor.clone();
            async move {
                endpoint
                    .accept(Duration::from_secs(10), Arc::default(), &executor)
                    .await
            }
        });
        executor.advance_clock(Duration::from_secs(11));
        assert!(accept.await.is_err());
    }
}

//! The `_zed.dev/` methods Zed offers ACP extensions: opening a thread in its project, and
//! starting one with the agent of the extension's connection.

use crate::thread_metadata_store::ThreadMetadataStore;
use crate::{Agent, AgentPanel, AgentThreadSource, NewExternalAgentThread};
use agent_client_protocol::v2::schema as acp_v2;
use agent_servers::AcpExtensionHostRequest;
use anyhow::{Context as _, Result, anyhow};
use gpui::{App, Entity, Task, WindowHandle};
use serde::Deserialize;
use serde_json::json;
use std::path::PathBuf;
use util::path_list::PathList;
use workspace::{MultiWorkspace, Workspace};

pub(crate) fn init(cx: &mut App) {
    agent_servers::set_acp_extension_host(
        |request, cx| Task::ready(handle(request, cx).map(|()| json!({}))),
        cx,
    );
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenThreadParams {
    session_id: String,
}

#[derive(Deserialize)]
struct NewThreadParams {
    /// A folder of the project to start the thread in. Default: the connection's project.
    cwd: Option<PathBuf>,
}

fn handle(request: AcpExtensionHostRequest, cx: &mut App) -> Result<()> {
    match request.method.as_str() {
        "open_thread" => {
            let params: OpenThreadParams = serde_json::from_value(request.params)?;
            let (thread_id, agent_id, folders) = ThreadMetadataStore::try_global(cx)
                .and_then(|store| {
                    store
                        .read(cx)
                        .entry_by_session(&acp_v2::SessionId::new(params.session_id))
                        .map(|metadata| {
                            let folders = metadata.folder_paths().clone();
                            (metadata.thread_id, metadata.agent_id.clone(), folders)
                        })
                })
                .context("unknown session")?;
            let agent = Agent::Custom { id: agent_id };
            // The thread opens in its own project, wherever it is open.
            in_agent_panel(
                find_workspace(
                    |workspace, cx| PathList::new(&workspace.read(cx).root_paths(cx)) == folders,
                    cx,
                ),
                |panel, window, cx| {
                    panel.load_agent_thread(
                        agent,
                        thread_id,
                        None,
                        None,
                        true,
                        AgentThreadSource::AgentPanel,
                        window,
                        cx,
                    )
                },
                cx,
            )
        }
        "new_thread" => {
            let params: NewThreadParams = serde_json::from_value(request.params)?;
            let target = match params.cwd {
                Some(cwd) => find_workspace(
                    |workspace, cx| {
                        workspace
                            .read(cx)
                            .root_paths(cx)
                            .iter()
                            .any(|root| root.as_ref() == cwd.as_path())
                    },
                    cx,
                ),
                None => {
                    let project = request.project.upgrade().context("the project is closed")?;
                    find_workspace(|workspace, cx| workspace.read(cx).project() == &project, cx)
                }
            };
            let action = NewExternalAgentThread {
                agent: request.agent_id,
            };
            in_agent_panel(
                target,
                |panel, window, cx| panel.new_external_agent_thread(&action, window, cx),
                cx,
            )
        }
        method => Err(anyhow!("unknown method _zed.dev/{method}")),
    }
}

/// The first open workspace that matches, with its window.
fn find_workspace(
    matches: impl Fn(&Entity<Workspace>, &App) -> bool,
    cx: &App,
) -> Option<(WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
    cx.windows()
        .into_iter()
        .filter_map(|window| window.downcast::<MultiWorkspace>())
        .find_map(|window| {
            let workspace = window
                .read(cx)
                .ok()?
                .workspaces()
                .find(|workspace| matches(workspace, cx))?
                .clone();
            Some((window, workspace))
        })
}

/// Brings the workspace and its agent panel to the front, then acts on the panel.
fn in_agent_panel(
    target: Option<(WindowHandle<MultiWorkspace>, Entity<Workspace>)>,
    act: impl FnOnce(&mut AgentPanel, &mut gpui::Window, &mut gpui::Context<AgentPanel>),
    cx: &mut App,
) -> Result<()> {
    let (window, workspace) = target.context("no open window for this project")?;
    window.update(cx, |multi_workspace, window, cx| {
        multi_workspace.activate(workspace.clone(), None, window, cx);
        window.activate_window();
        workspace.update(cx, |workspace, cx| {
            workspace.focus_panel::<AgentPanel>(window, cx);
            let panel = workspace
                .panel::<AgentPanel>(cx)
                .context("no agent panel")?;
            panel.update(cx, |panel, cx| act(panel, window, cx));
            anyhow::Ok(())
        })
    })?
}

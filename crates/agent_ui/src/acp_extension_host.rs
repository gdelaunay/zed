//! The `_zed.dev/` methods Zed offers ACP extensions: listing the threads of every agent,
//! opening a thread in its project, and starting one with the agent of the extension's
//! connection.

use crate::thread_metadata_store::ThreadMetadataStore;
use crate::{Agent, AgentPanel, AgentThreadSource, NewExternalAgentThread};
use acp_thread::ThreadStatus;
use agent_client_protocol::v2::schema as acp_v2;
use agent_servers::AcpExtensionHostRequest;
use anyhow::{Context as _, Result, anyhow};
use collections::HashMap;
use gpui::{App, Entity, Task, WindowHandle};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;
use util::path_list::PathList;
use workspace::{MultiWorkspace, Workspace};

pub(crate) fn init(cx: &mut App) {
    agent_servers::set_acp_extension_host(|request, cx| Task::ready(handle(request, cx)), cx);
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

fn handle(request: AcpExtensionHostRequest, cx: &mut App) -> Result<Value> {
    match request.method.as_str() {
        "list_threads" => Ok(json!({ "threads": list_threads(cx) })),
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

/// Brings the workspace and its agent panel to the front, then acts on the panel. Answers `{}`.
fn in_agent_panel(
    target: Option<(WindowHandle<MultiWorkspace>, Entity<Workspace>)>,
    act: impl FnOnce(&mut AgentPanel, &mut gpui::Window, &mut gpui::Context<AgentPanel>),
    cx: &mut App,
) -> Result<Value> {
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
            anyhow::Ok(json!({}))
        })
    })?
}

/// Every thread with a session, of every agent, with the state of those loaded in an agent panel.
fn list_threads(cx: &App) -> Vec<Value> {
    let Some(store) = ThreadMetadataStore::try_global(cx) else {
        return Vec::new();
    };
    let statuses = loaded_thread_statuses(cx);
    store
        .read(cx)
        .entries()
        .filter_map(|metadata| {
            let session_id = metadata.session_id.as_ref()?;
            let status = statuses.get(session_id).copied().unwrap_or("not_loaded");
            Some(json!({
                "sessionId": session_id,
                "agentId": metadata.agent_id.as_ref(),
                "title": metadata.title(),
                "folders": metadata.folder_paths().paths(),
                "createdAt": metadata.created_at,
                "updatedAt": metadata.updated_at,
                "archived": metadata.archived,
                "status": status,
            }))
        })
        .collect()
}

/// The state of the threads loaded in the agent panels, by session.
fn loaded_thread_statuses(cx: &App) -> HashMap<acp_v2::SessionId, &'static str> {
    let mut statuses = HashMap::default();
    let windows = cx
        .windows()
        .into_iter()
        .filter_map(|window| window.downcast::<MultiWorkspace>());
    for window in windows {
        let Ok(multi_workspace) = window.read(cx) else {
            continue;
        };
        for workspace in multi_workspace.workspaces() {
            let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
                continue;
            };
            for conversation_view in panel.read(cx).conversation_views() {
                let conversation_view = conversation_view.read(cx);
                let Some(thread_view) = conversation_view.root_thread_view() else {
                    continue;
                };
                let thread = thread_view.read(cx).thread.read(cx);
                let status = if conversation_view.root_thread_is_waiting_for_input(cx) {
                    "waiting_for_input"
                } else if thread.had_error() {
                    "error"
                } else {
                    match thread.status() {
                        ThreadStatus::Generating => "running",
                        ThreadStatus::Idle | ThreadStatus::Unconfirmed => "idle",
                    }
                };
                statuses.insert(thread.session_id().clone(), status);
            }
        }
    }
    statuses
}

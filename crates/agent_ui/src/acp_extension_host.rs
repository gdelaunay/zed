//! The `_zed.dev/` methods Zed offers ACP extensions: the threads of every agent with their
//! state, the projects Zed knows, opening a thread in its project, and starting a thread.
//!
//! Every answer names what Zed keys the thread on: `threadId` first, and `sessionId` once Zed
//! has written one — a draft is answered with `sessionId: null`.
//! A thread is only reachable while Zed holds it, so `list_threads` is a snapshot of the editor's
//! state, refreshed by whoever asks.

use crate::thread_metadata_store::{ThreadId, ThreadMetadataStore};
use crate::{Agent, AgentPanel, AgentThreadSource, NewExternalAgentThread};
use acp_thread::ThreadStatus;
use agent_client_protocol::v2::schema as acp_v2;
use agent_servers::AcpExtensionHostRequest;
use anyhow::{Context as _, Result, ensure};
use collections::{HashMap, HashSet};
use fs::Fs;
use gpui::{App, Context, Entity, Task, Window, WindowHandle};
use project::AgentId;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;
use util::path_list::PathList;
use workspace::{MultiWorkspace, SerializedWorkspaceLocation, Workspace, WorkspaceDb};

pub(crate) fn init(cx: &mut App) {
    agent_servers::set_acp_extension_host(
        |request, cx| {
            let task = match request.method.as_str() {
                "list_threads" => Task::ready(list_threads(cx)),
                "list_projects" => list_projects(cx),
                "open_thread" => Task::ready(open_thread(request.params, cx)),
                "new_thread" => Task::ready(new_thread(request, cx)),
                _ => return None,
            };
            Some(task)
        },
        cx,
    );
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenThreadParams {
    session_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewThreadParams {
    /// A folder of the project to start the thread in. Default: the connection's project.
    cwd: Option<PathBuf>,
    /// The agent to start the thread with. Default: the agent of the connection. An extension
    /// asks for another one to start a thread for an agent it is not wired to.
    agent_id: Option<String>,
}

/// Every thread of every agent, draft included (`sessionId` is null until Zed writes one),
/// with the state of those loaded in an agent panel.
fn list_threads(cx: &App) -> Result<Value> {
    let threads = ThreadMetadataStore::try_global(cx)
        .map(|store| {
            let statuses = loaded_thread_statuses(cx);
            store
                .read(cx)
                .entries()
                .map(|metadata| {
                    let status = metadata
                        .session_id
                        .as_ref()
                        .and_then(|id| statuses.get(id))
                        .copied()
                        .unwrap_or("not_loaded");
                    json!({
                        "threadId": metadata.thread_id.to_key_string(),
                        "sessionId": metadata.session_id.as_ref().map(|id| id.0.as_ref()),
                        "agentId": metadata.agent_id.as_ref(),
                        "title": metadata.title(),
                        "folders": metadata.folder_paths().paths(),
                        "createdAt": metadata.created_at,
                        "updatedAt": metadata.updated_at,
                        "archived": metadata.archived,
                        "status": status,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(json!({ "threads": threads }))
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

/// The projects Zed has open, or had open and can reopen, most recent first. A project with no
/// thread is here too: starting the first one is what the list is for. Remote projects are left
/// out — an extension runs on this machine, and its agent on the remote host.
fn list_projects(cx: &mut App) -> Task<Result<Value>> {
    let db = WorkspaceDb::global(cx);
    let fs = <dyn Fs>::global(cx);
    let open = open_path_lists(cx);
    cx.spawn(async move |_cx| {
        let workspaces = db.recent_project_workspaces(fs.as_ref()).await?;
        let projects = workspaces
            .iter()
            .filter(|workspace| matches!(workspace.location, SerializedWorkspaceLocation::Local))
            .map(|workspace| {
                json!({
                    "folderPaths": workspace.paths.paths(),
                    // Zed's display order: the one the sidebar and window names use.
                    "order": workspace.paths.order(),
                    "open": open.contains(&workspace.paths),
                })
            })
            .collect::<Vec<_>>();
        anyhow::Ok(json!({ "projects": projects }))
    })
}

/// The folders of the workspaces open in a window right now.
fn open_path_lists(cx: &App) -> HashSet<PathList> {
    let mut open = HashSet::default();
    let windows = cx
        .windows()
        .into_iter()
        .filter_map(|window| window.downcast::<MultiWorkspace>());
    for window in windows {
        let Ok(multi_workspace) = window.read(cx) else {
            continue;
        };
        for workspace in multi_workspace.workspaces() {
            open.insert(PathList::new(&workspace.read(cx).root_paths(cx)));
        }
    }
    open
}

/// Opens a thread in its own project, wherever that project is open.
fn open_thread(params: Value, cx: &mut App) -> Result<Value> {
    let params: OpenThreadParams = serde_json::from_value(params)?;
    let session_id = acp_v2::SessionId::new(params.session_id);
    let (thread_id, agent_id, folders) = ThreadMetadataStore::try_global(cx)
        .and_then(|store| {
            store
                .read(cx)
                .entry_by_session(&session_id)
                .map(|metadata| {
                    let folders = metadata.folder_paths().clone();
                    (metadata.thread_id, metadata.agent_id.clone(), folders)
                })
        })
        .context("unknown session")?;
    let target = find_workspace(
        |workspace, cx| PathList::new(&workspace.read(cx).root_paths(cx)) == folders,
        cx,
    );
    in_agent_panel(
        target,
        |panel, window, cx| {
            panel.load_agent_thread(
                Agent::from(agent_id),
                thread_id,
                None,
                None,
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
            // The session was the question: answer it back, so the caller learns which
            // thread Zed keys it on.
            Ok(answered(thread_id, Some(session_id)))
        },
        cx,
    )
}

/// Starts a thread with the agent of the extension's connection, or with `agentId` when given.
fn new_thread(request: AcpExtensionHostRequest, cx: &mut App) -> Result<Value> {
    let params: NewThreadParams = serde_json::from_value(request.params)?;
    // The target comes first: agents are known to the project the thread starts in, which is not
    // the caller's project when `cwd` names another one, and that one may be open while the
    // caller's window has closed.
    let project = request.project.upgrade();
    let target = match params.cwd.as_deref() {
        Some(cwd) => {
            // Both sides go through `PathList`, which sanitizes the platform's casing and prefix
            // quirks; the folder is one of the workspace's roots, not necessarily its only one.
            let want = PathList::new(&[cwd]);
            find_workspace(
                |workspace, cx| {
                    let roots = workspace.read(cx).root_paths(cx);
                    let list = PathList::new(&roots);
                    list.paths()
                        .iter()
                        .any(|root| want.paths().iter().any(|want| want == root.as_path()))
                },
                cx,
            )
        }
        None => find_workspace(
            |workspace, cx| Some(workspace.read(cx).project()) == project.as_ref(),
            cx,
        ),
    };
    let (window, workspace) = target.context("no open window for this project")?;
    let agent = match params.agent_id.as_deref() {
        None => request.agent_id,
        Some(agent_id) => {
            // Without this, Zed opens a thread with its last used agent and the extension never
            // learns that the agent it asked for is not installed.
            let known = workspace
                .read(cx)
                .project()
                .read(cx)
                .agent_server_store()
                .read(cx)
                .external_agents()
                .any(|known| known.as_ref() == agent_id);
            ensure!(known, "unknown agent: {agent_id}");
            AgentId::new(agent_id)
        }
    };
    in_agent_panel(
        Some((window, workspace.clone())),
        move |panel, window, cx| {
            // `new_external_agent_thread` is a silent no-op unless its project shows a folder;
            // check the same condition first, so the answer never names a thread that was not
            // created.
            ensure!(
                workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .visible_worktrees(cx)
                    .next()
                    .is_some(),
                "no visible folder in the target project"
            );
            // Like the panel's `+`, this lands on the parked empty draft when there is one for
            // this agent: an extension asking for a thread gets the thread Zed would show, not a
            // second empty one. The session is not answered here — it exists once the agent
            // answers `session/new`, which the extension sees on its own port.
            panel.new_external_agent_thread(&NewExternalAgentThread { agent }, window, cx);
            match panel.active_conversation_view() {
                Some(conversation) => Ok(answered(conversation.read(cx).thread_id, None)),
                None => Ok(json!({})),
            }
        },
        cx,
    )
}

/// What an action that created or opened a thread answers.
fn answered(thread_id: ThreadId, session_id: Option<acp_v2::SessionId>) -> Value {
    let mut answer = json!({ "threadId": thread_id.to_key_string() });
    if let Some(session_id) = session_id {
        answer["sessionId"] = json!(session_id.0.as_ref());
    }
    answer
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
    act: impl FnOnce(&mut AgentPanel, &mut Window, &mut Context<AgentPanel>) -> Result<Value>,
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
            panel.update(cx, |panel, cx| act(panel, window, cx))
        })
    })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread_metadata_store::ThreadMetadata;
    use db::sqlez::statement::Statement;
    use gpui::TestAppContext;
    use project::{Project, WorktreePaths};
    use std::path::Path;
    use std::sync::Arc;
    use util::path;

    #[test]
    fn new_thread_params_default_to_the_connections_agent_and_project() {
        let params: NewThreadParams = serde_json::from_value(json!({})).unwrap();
        assert_eq!(params.agent_id, None);
        assert_eq!(params.cwd, None);

        let params: NewThreadParams = serde_json::from_value(json!({
            "agentId": "codex-acp",
            "cwd": path!("/repo"),
        }))
        .unwrap();
        assert_eq!(params.agent_id.as_deref(), Some("codex-acp"));
        assert_eq!(params.cwd.as_deref(), Some(Path::new(path!("/repo"))));
    }

    #[test]
    fn an_answer_names_the_thread_and_the_session_when_it_has_one() {
        let thread_id = ThreadId::new();
        assert_eq!(
            answered(thread_id, None),
            json!({ "threadId": thread_id.to_key_string() }),
            "no session yet: the extension sees `session/new` on its port"
        );
        assert_eq!(
            answered(thread_id, Some(acp_v2::SessionId::new("s1"))),
            json!({ "threadId": thread_id.to_key_string(), "sessionId": "s1" }),
        );
    }

    #[gpui::test]
    async fn projects_are_the_recent_local_ones_marked_open_or_not(cx: &mut TestAppContext) {
        let fs = project::FakeFs::new(cx.background_executor.clone());
        let folders = [path!("/repo/a"), path!("/repo/b")];
        for folder in folders {
            // Zed drops the projects that no longer exist on disk.
            fs.create_dir(Path::new(folder)).await.unwrap();
        }
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            <dyn Fs>::set_global(fs, cx);
        });
        let db = cx.update(|cx| WorkspaceDb::global(cx));
        let first = db.next_id().await.unwrap();
        let second = db.next_id().await.unwrap();
        for (id, folder, timestamp) in [
            (first, folders[0], "2026-01-02 00:00:00"),
            (second, folders[1], "2026-01-03 00:00:00"),
        ] {
            let paths = PathList::new(&[Path::new(folder)]).serialize();
            db.write(move |conn| {
                let mut statement = Statement::prepare(
                    conn,
                    "UPDATE workspaces SET paths = ?2, paths_order = ?3, timestamp = ?4 WHERE workspace_id = ?1",
                )?;
                let mut next = statement.bind(&id, 1)?;
                next = statement.bind(&paths.paths, next)?;
                next = statement.bind(&paths.order, next)?;
                statement.bind(&timestamp, next)?;
                statement.exec()
            })
            .await
            .unwrap();
        }

        let answer = cx.update(|cx| list_projects(cx)).await.unwrap();
        let projects = answer["projects"].as_array().unwrap();
        assert_eq!(
            projects.len(),
            2,
            "both projects come back, the most recent first"
        );
        assert_eq!(projects[0]["folderPaths"], json!([folders[1]]));
        assert_eq!(projects[0]["open"], json!(false));
    }

    /// The strict minimum to bring up a window: settings, database, filesystem.
    fn init_window(cx: &mut TestAppContext) -> Arc<project::FakeFs> {
        // `FakeFs::new` already returns an `Arc`: install that one as the global `Fs`.
        let fs = project::FakeFs::new(cx.background_executor.clone());
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            release_channel::init("0.0.0".parse().unwrap(), cx);
            <dyn Fs>::set_global(fs.clone(), cx);
            ThreadMetadataStore::init_global(cx);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });
        cx.run_until_parked();
        fs
    }

    #[gpui::test]
    async fn a_project_loaded_in_a_window_is_marked_open(cx: &mut TestAppContext) {
        let folder = path!("/repo/b");
        let fs = init_window(cx);
        fs.create_dir(Path::new(folder)).await.unwrap();
        let db = cx.update(|cx| WorkspaceDb::global(cx));
        let id = db.next_id().await.unwrap();
        let paths = PathList::new(&[Path::new(folder)]).serialize();
        db.write(move |conn| {
            let mut statement = Statement::prepare(
                conn,
                "UPDATE workspaces SET paths = ?2, paths_order = ?3 WHERE workspace_id = ?1",
            )?;
            let mut next = statement.bind(&id, 1)?;
            next = statement.bind(&paths.paths, next)?;
            statement.bind(&paths.order, next)?;
            statement.exec()
        })
        .await
        .unwrap();

        let answer = cx.update(|cx| list_projects(cx)).await.unwrap();
        assert_eq!(answer["projects"][0]["open"], json!(false), "no window yet");

        let project = Project::test(fs.clone(), [Path::new(folder)], cx).await;
        cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let answer = cx.update(|cx| list_projects(cx)).await.unwrap();
        assert_eq!(
            answer["projects"][0]["open"],
            json!(true),
            "the window loads that project: the phone can thread into it without launching Zed"
        );
    }

    /// A draft is a thread Zed shows before it has a session: `list_threads` must answer it
    /// with `sessionId: null`, or the phone mirroring Zed is blind to half of the sidebar.
    #[gpui::test]
    async fn list_threads_answers_drafts_without_a_session(cx: &mut TestAppContext) {
        init_window(cx);
        let paths = PathList::new(&[Path::new(path!("/repo/a"))]);
        let now = chrono::Utc::now();
        let draft = ThreadMetadata {
            thread_id: ThreadId::new(),
            session_id: None,
            agent_id: AgentId::new("claude-acp"),
            title: None,
            title_override: None,
            updated_at: now,
            created_at: Some(now),
            interacted_at: None,
            worktree_paths: WorktreePaths::from_folder_paths(&paths),
            remote_connection: None,
            archived: false,
        };
        let named = ThreadMetadata {
            thread_id: ThreadId::new(),
            session_id: Some(acp_v2::SessionId::new("s1")),
            title: Some("Refactor parser".into()),
            ..draft.clone()
        };
        cx.update(|cx| {
            let store = ThreadMetadataStore::global(cx);
            store.update(cx, |store, cx| {
                store.save_all(vec![draft.clone(), named.clone()], cx)
            });
        });
        cx.run_until_parked();

        let answer = cx.update(|cx| list_threads(cx)).unwrap();
        let threads = answer["threads"].as_array().unwrap();
        assert_eq!(
            threads.len(),
            2,
            "the draft is listed, not filtered: a phone mirroring Zed sees the draft too"
        );
        let line = |id: ThreadId| {
            threads
                .iter()
                .find(|t| t["threadId"] == json!(id.to_key_string()))
                .cloned()
                .unwrap_or(Value::Null)
        };
        let draft_line = line(draft.thread_id);
        assert_ne!(draft_line, Value::Null, "the draft row is present");
        assert_eq!(draft_line["sessionId"], Value::Null);
        assert_eq!(draft_line["status"], json!("not_loaded"));
        assert_eq!(line(named.thread_id)["sessionId"], json!("s1"));
        assert_eq!(line(named.thread_id)["title"], json!("Refactor parser"));
    }

    #[gpui::test]
    async fn an_unknown_agent_is_refused(cx: &mut TestAppContext) {
        let fs = init_window(cx);
        fs.create_dir(Path::new(path!("/repo/a"))).await.unwrap();
        let project = Project::test(fs.clone(), [Path::new(path!("/repo/a"))], cx).await;
        cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        cx.run_until_parked();

        // Nothing is registered as an external agent in this test project: a wrong id is an error,
        // not a thread opened with whatever agent Zed used last.
        let error = cx.update(|cx| {
            new_thread(
                AcpExtensionHostRequest {
                    agent_id: AgentId::new("claude-acp"),
                    project: project.downgrade(),
                    method: "new_thread".into(),
                    params: json!({ "agentId": "nope" }),
                },
                cx,
            )
            .unwrap_err()
            .to_string()
        });
        assert!(
            error.contains("unknown agent"),
            "refused instead of opening the wrong agent: {error}"
        );
    }
}

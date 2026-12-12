use std::ops::Range;

use agent_servers::{
    AcpExtensionSource, AcpExtensionsSettings, InterceptingAcpExtension, install_acp_extension,
    intercepting_acp_extensions,
};
use client::zed_urls;
use collections::HashMap;
use editor::{Editor, EditorElement, EditorStyle};
use fs::Fs;
use gpui::{
    AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    KeyContext, ParentElement, Render, RenderOnce, SharedString, Styled, Subscription, Task,
    TextStyle, UniformListScrollHandle, WeakEntity, Window, point, uniform_list,
};
use project::agent_server_store::{AllAgentServersSettings, CustomAgentServerSettings};
use project::{AgentRegistryStore, Project, RegistryAgent, RegistryExtension};
use settings::{
    AcpExtensionLevel, AcpExtensionSettingsContent, Settings, SettingsStore, update_settings_file,
};
use theme_settings::ThemeSettings;
use ui::{
    ButtonStyle, Chip, ListItem, ListItemSpacing, Modal, ModalHeader, ScrollableHandle, Section,
    Switch, ToggleButtonGroup, ToggleButtonGroupSize, ToggleButtonGroupStyle, ToggleButtonSimple,
    Tooltip, WithScrollbar, prelude::*,
};
use util::ResultExt as _;
use workspace::{
    ModalView, Workspace,
    item::{Item, ItemEvent},
};

/// What the page lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RegistryKind {
    Agents,
    Extensions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RegistryFilter {
    All,
    Installed,
    NotInstalled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RegistryInstallStatus {
    NotInstalled,
    InstalledRegistry,
    InstalledCustom,
}

#[derive(Clone, Copy, Debug)]
struct InstalledExtension {
    enabled: bool,
    /// The level it was installed with.
    level: Option<AcpExtensionLevel>,
}

/// An extension being installed from this page, until it is ready to run.
#[derive(Clone, Debug)]
enum ExtensionInstallation {
    Installing,
    Failed(SharedString),
}

#[derive(IntoElement)]
struct AgentRegistryCard {
    children: Vec<AnyElement>,
}

impl AgentRegistryCard {
    fn new() -> Self {
        Self {
            children: Vec::new(),
        }
    }
}

impl ParentElement for AgentRegistryCard {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements)
    }
}

impl RenderOnce for AgentRegistryCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        div().w_full().child(
            v_flex()
                .p_3()
                .mt_4()
                .w_full()
                .min_h(rems_from_px(86_f32))
                .gap_2()
                .bg(cx.theme().colors().elevated_surface_background.opacity(0.5))
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .rounded_md()
                .children(self.children),
        )
    }
}

pub struct AgentRegistryPage {
    registry_store: Entity<AgentRegistryStore>,
    project: WeakEntity<Project>,
    workspace: WeakEntity<Workspace>,
    /// Their order matters from two on.
    intercepting_extensions: Vec<InterceptingAcpExtension>,
    intercepting_extensions_task: Task<()>,
    list: UniformListScrollHandle,
    registry_agents: Vec<RegistryAgent>,
    registry_extensions: Vec<RegistryExtension>,
    /// Indices into the agents or the extensions, depending on `kind`.
    filtered_registry_indices: Vec<usize>,
    installed_statuses: HashMap<String, RegistryInstallStatus>,
    /// Registry extensions in the settings, by id.
    installed_extensions: HashMap<String, InstalledExtension>,
    extension_installations: HashMap<String, ExtensionInstallation>,
    query_editor: Entity<Editor>,
    kind: RegistryKind,
    filter: RegistryFilter,
    _subscriptions: Vec<gpui::Subscription>,
}

impl AgentRegistryPage {
    pub fn new(
        workspace: &Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        let project = workspace.project().downgrade();
        let workspace_handle = workspace.weak_handle();
        cx.new(|cx| {
            let registry_store = AgentRegistryStore::global(cx);
            let query_editor = cx.new(|cx| {
                let mut input = Editor::single_line(window, cx);
                input.set_placeholder_text("Search...", window, cx);
                input
            });
            cx.subscribe(&query_editor, Self::on_query_change).detach();

            let mut subscriptions = Vec::new();
            subscriptions.push(cx.observe(&registry_store, |this, _, cx| {
                this.reload_registry_agents(cx);
                this.refresh_intercepting_extensions(cx);
            }));
            subscriptions.push(cx.observe_global::<SettingsStore>(|this, cx| {
                this.filter_registry_agents(cx);
                this.refresh_intercepting_extensions(cx);
            }));

            let mut this = Self {
                registry_store,
                project,
                workspace: workspace_handle,
                intercepting_extensions: Vec::new(),
                intercepting_extensions_task: Task::ready(()),
                list: UniformListScrollHandle::new(),
                registry_agents: Vec::new(),
                registry_extensions: Vec::new(),
                filtered_registry_indices: Vec::new(),
                installed_statuses: HashMap::default(),
                installed_extensions: HashMap::default(),
                extension_installations: HashMap::default(),
                query_editor,
                kind: RegistryKind::Agents,
                filter: RegistryFilter::All,
                _subscriptions: subscriptions,
            };

            this.reload_registry_agents(cx);
            this.refresh_intercepting_extensions(cx);
            this.registry_store
                .update(cx, |store, cx| store.refresh(cx));

            this
        })
    }

    fn reload_registry_agents(&mut self, cx: &mut Context<Self>) {
        let registry = self.registry_store.read(cx);
        self.registry_agents = registry.agents().to_vec();
        self.registry_extensions = registry.extensions().to_vec();
        self.registry_agents.sort_by(compare_by_name);
        self.registry_extensions
            .sort_by(|left, right| compare_by_name(&left.distribution, &right.distribution));
        self.filter_registry_agents(cx);
    }

    fn refresh_installed_statuses(&mut self, cx: &mut Context<Self>) {
        let settings = cx
            .global::<SettingsStore>()
            .get::<AllAgentServersSettings>(None);
        self.installed_statuses.clear();
        for (id, settings) in settings.iter() {
            let status = match settings {
                CustomAgentServerSettings::Registry { .. } => {
                    RegistryInstallStatus::InstalledRegistry
                }
                CustomAgentServerSettings::Custom { .. } => RegistryInstallStatus::InstalledCustom,
            };
            self.installed_statuses.insert(id.clone(), status);
        }

        self.installed_extensions = AcpExtensionsSettings::get_global(cx)
            .0
            .iter()
            .filter_map(|entry| match &entry.source {
                AcpExtensionSource::Registry { id, level } => Some((
                    id.clone(),
                    InstalledExtension {
                        enabled: entry.enabled,
                        level: *level,
                    },
                )),
                AcpExtensionSource::Local { .. } | AcpExtensionSource::Incomplete => None,
            })
            .collect();
    }

    fn refresh_intercepting_extensions(&mut self, cx: &mut Context<Self>) {
        let extensions = intercepting_acp_extensions(cx);
        self.intercepting_extensions_task = cx.spawn(async move |this, cx| {
            let extensions = extensions.await;
            this.update(cx, |this, cx| {
                if this.intercepting_extensions != extensions {
                    this.intercepting_extensions = extensions;
                    cx.notify();
                }
            })
            .ok();
        });
    }

    fn open_extension_order(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let page = cx.entity();
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, |_, cx| ExtensionOrderModal::new(page, cx));
            })
            .log_err();
    }

    fn install_status(&self, id: &str) -> RegistryInstallStatus {
        self.installed_statuses
            .get(id)
            .copied()
            .unwrap_or(RegistryInstallStatus::NotInstalled)
    }

    fn search_query(&self, cx: &mut App) -> Option<String> {
        let search = self.query_editor.read(cx).text(cx);
        if search.trim().is_empty() {
            None
        } else {
            Some(search)
        }
    }

    fn filter_registry_agents(&mut self, cx: &mut Context<Self>) {
        self.refresh_installed_statuses(cx);
        let search = self.search_query(cx).map(|search| search.to_lowercase());
        let filter = self.filter;

        let entries: Vec<(&RegistryAgent, bool)> = match self.kind {
            RegistryKind::Agents => self
                .registry_agents
                .iter()
                .map(|agent| {
                    let installed = self.install_status(agent.id().as_ref())
                        != RegistryInstallStatus::NotInstalled;
                    (agent, installed)
                })
                .collect(),
            RegistryKind::Extensions => self
                .registry_extensions
                .iter()
                .map(|extension| {
                    let installed = self
                        .installed_extensions
                        .contains_key(extension.id().as_ref());
                    (&extension.distribution, installed)
                })
                .collect(),
        };

        self.filtered_registry_indices = entries
            .into_iter()
            .enumerate()
            .filter(|(_, (agent, installed))| {
                let matches_search = search.as_ref().is_none_or(|query| {
                    let query = query.as_str();
                    agent.id().as_ref().to_lowercase().contains(query)
                        || agent.name().as_ref().to_lowercase().contains(query)
                        || agent.description().as_ref().to_lowercase().contains(query)
                });
                let matches_filter = match filter {
                    RegistryFilter::All => true,
                    RegistryFilter::Installed => *installed,
                    RegistryFilter::NotInstalled => !*installed,
                };
                matches_search && matches_filter
            })
            .map(|(index, _)| index)
            .collect();

        cx.notify();
    }

    fn scroll_to_top(&mut self, cx: &mut Context<Self>) {
        self.list.set_offset(point(px(0.), px(0.)));
        cx.notify();
    }

    fn on_query_change(
        &mut self,
        _: Entity<Editor>,
        event: &editor::EditorEvent,
        cx: &mut Context<Self>,
    ) {
        if let editor::EditorEvent::Edited { .. } = event {
            self.filter_registry_agents(cx);
            self.scroll_to_top(cx);
        }
    }

    fn render_search(&self, cx: &mut Context<Self>) -> Div {
        let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add("BufferSearchBar");

        h_flex()
            .key_context(key_context)
            .h_8()
            .min_w(rems_from_px(384_f32))
            .flex_1()
            .pl_1p5()
            .pr_2()
            .gap_2()
            .border_1()
            .border_color(cx.theme().colors().border)
            .rounded_md()
            .child(Icon::new(IconName::MagnifyingGlass).color(Color::Muted))
            .child(self.render_text_input(&self.query_editor, cx))
    }

    fn render_text_input(
        &self,
        editor: &Entity<Editor>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let settings = ThemeSettings::get_global(cx);
        let text_style = TextStyle {
            color: if editor.read(cx).read_only(cx) {
                cx.theme().colors().text_disabled
            } else {
                cx.theme().colors().text
            },
            font_family: settings.ui_font.family.clone(),
            font_features: settings.ui_font.features.clone(),
            font_fallbacks: settings.ui_font.fallbacks.clone(),
            font_size: rems(0.875).into(),
            font_weight: settings.ui_font.weight,
            line_height: relative(1.3),
            ..Default::default()
        };

        EditorElement::new(
            editor,
            EditorStyle {
                background: cx.theme().colors().editor_background,
                local_player: cx.theme().players().local(),
                text: text_style,
                ..Default::default()
            },
        )
    }

    fn render_empty_state(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let has_search = self.search_query(cx).is_some();
        let registry_store = self.registry_store.read(cx);
        let is_fetching = registry_store.is_fetching();
        let fetch_error = registry_store.fetch_error();
        let noun = match self.kind {
            RegistryKind::Agents => "agents",
            RegistryKind::Extensions => "extensions",
        };

        let message: SharedString = if is_fetching {
            "Loading registry...".into()
        } else if fetch_error.is_some() {
            "Failed to load the ACP registry. Please check your connection and try again.".into()
        } else {
            let qualifier = match self.filter {
                RegistryFilter::All => "",
                RegistryFilter::Installed => "installed ",
                RegistryFilter::NotInstalled => "uninstalled ",
            };
            if has_search {
                format!("No {qualifier}{noun} match your search.").into()
            } else if self.filter == RegistryFilter::All {
                format!("No {noun} available.").into()
            } else {
                format!("No {qualifier}{noun}.").into()
            }
        };

        h_flex()
            .py_4()
            .min_w_0()
            .w_full()
            .gap_1p5()
            .items_start()
            .when(fetch_error.is_some(), |this| {
                this.child(
                    Icon::new(IconName::Warning)
                        .size(IconSize::Small)
                        .color(Color::Warning),
                )
            })
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_1()
                    .child(Label::new(message))
                    .when_some(fetch_error.clone(), |this, fetch_error| {
                        this.child(
                            Label::new(fetch_error)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    }),
            )
            .when_some(fetch_error, |this, _| {
                let registry_store = self.registry_store.clone();
                this.child(
                    Button::new("retry-agent-registry", "Retry")
                        .style(ButtonStyle::Outlined)
                        .size(ButtonSize::Compact)
                        .on_click(move |_, _, cx| {
                            registry_store.update(cx, |store, cx| store.refresh(cx));
                        }),
                )
            })
    }

    fn render_agents(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AgentRegistryCard> {
        range
            .map(|index| {
                let Some(entry_index) = self.filtered_registry_indices.get(index).copied() else {
                    return self.render_missing_agent();
                };
                match self.kind {
                    RegistryKind::Agents => match self.registry_agents.get(entry_index) {
                        Some(agent) => self.render_registry_agent(agent, cx),
                        None => self.render_missing_agent(),
                    },
                    RegistryKind::Extensions => match self.registry_extensions.get(entry_index) {
                        Some(extension) => self.render_registry_extension(extension, cx),
                        None => self.render_missing_agent(),
                    },
                }
            })
            .collect()
    }

    fn render_missing_agent(&self) -> AgentRegistryCard {
        AgentRegistryCard::new().child(
            Label::new("Missing registry entry.")
                .size(LabelSize::Small)
                .color(Color::Muted),
        )
    }

    fn render_registry_agent(
        &self,
        agent: &RegistryAgent,
        cx: &mut Context<Self>,
    ) -> AgentRegistryCard {
        let install_status = self.install_status(agent.id().as_ref());
        let install_button =
            self.install_button(agent, install_status, agent.supports_current_platform(), cx);
        render_card(agent, None, install_button.into_any_element(), None)
    }

    fn render_registry_extension(
        &self,
        extension: &RegistryExtension,
        cx: &mut Context<Self>,
    ) -> AgentRegistryCard {
        let id = extension.id().to_string();
        let installation = self.extension_installations.get(&id).cloned();
        let installed = self.installed_extensions.get(&id).copied();
        // The registry now declares a higher level than the extension was installed with.
        let needs_consent = installed
            .is_some_and(|installed| installed.level.is_none_or(|level| extension.level > level));
        let button_id = SharedString::from(format!("install-extension-{id}"));

        let actions = match (&installation, installed) {
            (Some(ExtensionInstallation::Installing), _) => Button::new(button_id, "Installing…")
                .style(ButtonStyle::OutlinedGhost)
                .disabled(true)
                .into_any_element(),
            _ if !extension.distribution.supports_current_platform() => {
                Button::new(button_id, "Unavailable")
                    .style(ButtonStyle::OutlinedGhost)
                    .disabled(true)
                    .into_any_element()
            }
            (_, None) => Button::new(button_id, "Install")
                .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                .start_icon(
                    Icon::new(IconName::Download)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .on_click(cx.listener({
                    let extension = extension.clone();
                    move |this, _, _, cx| this.install_extension(extension.clone(), cx)
                }))
                .into_any_element(),
            (_, Some(_)) if needs_consent => h_flex()
                .gap_2()
                .child(
                    Button::new(
                        SharedString::from(format!("allow-extension-{id}")),
                        format!("Allow {}", level_name(extension.level)),
                    )
                    .style(ButtonStyle::Tinted(ui::TintColor::Warning))
                    .on_click({
                        let id = id.clone();
                        let level = extension.level;
                        move |_, _, cx| {
                            let id = id.clone();
                            update_settings_file(<dyn Fs>::global(cx), cx, move |settings, _| {
                                for entry in settings.acp_extensions.iter_mut().flatten() {
                                    if entry.registry.as_deref() == Some(id.as_str()) {
                                        entry.level = Some(level);
                                    }
                                }
                            });
                        }
                    }),
                )
                .child(remove_extension_button(button_id, id.clone(), cx))
                .into_any_element(),
            (Some(ExtensionInstallation::Failed(_)), Some(_)) => {
                Button::new(button_id, "Retry Install")
                    .style(ButtonStyle::Outlined)
                    .on_click(cx.listener({
                        let extension = extension.clone();
                        move |this, _, _, cx| this.install_extension(extension.clone(), cx)
                    }))
                    .into_any_element()
            }
            (None, Some(InstalledExtension { enabled, .. })) => h_flex()
                .gap_2()
                .child(
                    Switch::new(
                        SharedString::from(format!("enable-extension-{id}")),
                        enabled.into(),
                    )
                    .on_click({
                        let id = id.clone();
                        move |state, _, cx| {
                            let id = id.clone();
                            let enabled = state == &ToggleState::Selected;
                            update_settings_file(<dyn Fs>::global(cx), cx, move |settings, _| {
                                for entry in settings.acp_extensions.iter_mut().flatten() {
                                    if entry.registry.as_deref() == Some(id.as_str()) {
                                        entry.enabled = Some(enabled);
                                    }
                                }
                            });
                        }
                    }),
                )
                .child(remove_extension_button(button_id, id.clone(), cx))
                .into_any_element(),
        };

        let notice = match installation {
            Some(ExtensionInstallation::Failed(error)) => Some((error, Color::Error)),
            _ if needs_consent => Some((
                format!(
                    "Now asks for the {} level: it does not run until you allow it.",
                    level_name(extension.level)
                )
                .into(),
                Color::Warning,
            )),
            _ => None,
        };
        let level = extension.level;
        render_card(
            &extension.distribution,
            // Chip ids are their labels, which several extensions share: the tooltip needs its own.
            Some(
                div()
                    .id(SharedString::from(format!("extension-level-{id}")))
                    .tooltip(move |_, cx| Tooltip::simple(level_description(level), cx))
                    .child(Chip::new(level_name(level)))
                    .into_any_element(),
            ),
            actions,
            notice,
        )
    }

    /// Adds the extension to the settings and installs it now, rather than on its first run.
    fn install_extension(&mut self, extension: RegistryExtension, cx: &mut Context<Self>) {
        let id = extension.id().to_string();
        update_settings_file(<dyn Fs>::global(cx), cx, {
            let id = id.clone();
            let level = extension.level;
            move |settings, _| {
                let extensions = settings.acp_extensions.get_or_insert_default();
                if !extensions
                    .iter()
                    .any(|entry| entry.registry.as_deref() == Some(id.as_str()))
                {
                    extensions.push(AcpExtensionSettingsContent {
                        registry: Some(id),
                        level: Some(level),
                        manifest: None,
                        command: None,
                        args: Vec::new(),
                        env: Default::default(),
                        enabled: None,
                        stall_timeout: None,
                        on_failure: None,
                    });
                }
            }
        });

        let installation = self
            .project
            .update(cx, |project, cx| {
                install_acp_extension(&extension, HashMap::default(), project, cx)
            })
            .and_then(|installation| installation);
        self.extension_installations
            .insert(id.clone(), ExtensionInstallation::Installing);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = match installation {
                Ok(installation) => installation.await.map(|_| ()),
                Err(error) => Err(error),
            };
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.extension_installations.remove(&id);
                    }
                    Err(error) => {
                        log::warn!("ACP extension {id} not installed: {error:#}");
                        this.extension_installations.insert(
                            id,
                            ExtensionInstallation::Failed(format!("{error:#}").into()),
                        );
                    }
                }
                cx.notify();
            })
        })
        .detach_and_log_err(cx);
    }

    fn install_button(
        &self,
        agent: &RegistryAgent,
        install_status: RegistryInstallStatus,
        supports_current_platform: bool,
        cx: &mut Context<Self>,
    ) -> Button {
        let button_id = SharedString::from(format!("install-agent-{}", agent.id()));

        if !supports_current_platform {
            return Button::new(button_id, "Unavailable")
                .style(ButtonStyle::OutlinedGhost)
                .disabled(true);
        }

        match install_status {
            RegistryInstallStatus::NotInstalled => {
                let fs = <dyn Fs>::global(cx);
                let agent_id = agent.id().to_string();
                Button::new(button_id, "Install")
                    .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                    .start_icon(
                        Icon::new(IconName::Download)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .on_click(move |_, window, cx| {
                        update_settings_file(fs.clone(), cx, {
                            let agent_id = agent_id.clone();
                            move |settings, _| {
                                let agent_servers = settings.agent_servers.get_or_insert_default();
                                agent_servers.entry(agent_id).or_insert_with(|| {
                                    settings::CustomAgentServerSettings::Registry {
                                        default_mode: None,
                                        env: Default::default(),
                                        default_config_options: HashMap::default(),
                                        favorite_config_option_values: HashMap::default(),
                                    }
                                });
                            }
                        });
                        window.dispatch_action(
                            Box::new(zed_actions::agent::SelectAgent {
                                agent: agent_id.clone(),
                            }),
                            cx,
                        );
                    })
            }
            RegistryInstallStatus::InstalledRegistry => {
                let fs = <dyn Fs>::global(cx);
                let agent_id = agent.id().to_string();
                Button::new(button_id, "Remove")
                    .style(ButtonStyle::OutlinedGhost)
                    .on_click(move |_, _, cx| {
                        let agent_id = agent_id.clone();
                        update_settings_file(fs.clone(), cx, move |settings, _| {
                            let Some(agent_servers) = settings.agent_servers.as_mut() else {
                                return;
                            };
                            if let Some(entry) = agent_servers.get(agent_id.as_str())
                                && matches!(
                                    entry,
                                    settings::CustomAgentServerSettings::Registry { .. }
                                )
                            {
                                agent_servers.remove(agent_id.as_str());
                            }
                        });
                    })
            }
            RegistryInstallStatus::InstalledCustom => Button::new(button_id, "Installed")
                .style(ButtonStyle::OutlinedGhost)
                .disabled(true),
        }
    }

    fn select_kind(&mut self, kind: RegistryKind, cx: &mut Context<Self>) {
        self.kind = kind;
        self.filter_registry_agents(cx);
        self.scroll_to_top(cx);
    }

    fn select_filter(&mut self, filter: RegistryFilter, cx: &mut Context<Self>) {
        self.filter = filter;
        self.filter_registry_agents(cx);
        self.scroll_to_top(cx);
    }
}

fn compare_by_name(left: &RegistryAgent, right: &RegistryAgent) -> std::cmp::Ordering {
    left.name()
        .as_ref()
        .to_lowercase()
        .cmp(&right.name().as_ref().to_lowercase())
        .then_with(|| {
            left.id()
                .as_ref()
                .to_lowercase()
                .cmp(&right.id().as_ref().to_lowercase())
        })
}

fn level_name(level: AcpExtensionLevel) -> &'static str {
    match level {
        AcpExtensionLevel::Read => "read",
        AcpExtensionLevel::Act => "act",
        AcpExtensionLevel::Intercept => "intercept",
    }
}

fn level_description(level: AcpExtensionLevel) -> &'static str {
    match level {
        AcpExtensionLevel::Read => {
            "Sees the messages between Zed and the agent, and cannot change them."
        }
        AcpExtensionLevel::Act => {
            "Sees the messages, sends its own to the agent, and can answer the agent's questions, such as tool permissions."
        }
        AcpExtensionLevel::Intercept => {
            "Sits between Zed and the agent: it can change, hold, or answer any message."
        }
    }
}

fn remove_extension_button(button_id: SharedString, id: String, cx: &App) -> Button {
    let fs = <dyn Fs>::global(cx);
    Button::new(button_id, "Remove")
        .style(ButtonStyle::OutlinedGhost)
        .on_click(move |_, _, cx| {
            let id = id.clone();
            update_settings_file(fs.clone(), cx, move |settings, _| {
                if let Some(extensions) = settings.acp_extensions.as_mut() {
                    extensions.retain(|entry| entry.registry.as_deref() != Some(id.as_str()));
                }
            });
        })
}

/// A registry entry: an agent, or an extension with its level as `badge`.
fn render_card(
    agent: &RegistryAgent,
    badge: Option<AnyElement>,
    actions: AnyElement,
    notice: Option<(SharedString, Color)>,
) -> AgentRegistryCard {
    let supports_current_platform = agent.supports_current_platform();

    let icon = match agent.icon_path() {
        Some(icon_path) => Icon::from_external_svg(icon_path.clone()),
        None => Icon::new(IconName::Sparkle),
    }
    .size(IconSize::Medium)
    .color(Color::Muted);

    let repository_button = agent.repository().map(|repository| {
        let repository_for_tooltip = repository.clone();
        let repository_for_click = repository.to_string();

        IconButton::new(
            SharedString::from(format!("agent-repo-{}", agent.id())),
            IconName::Github,
        )
        .icon_size(IconSize::Small)
        .tooltip(move |_, cx| {
            Tooltip::with_meta("Visit Repository", None, repository_for_tooltip.clone(), cx)
        })
        .on_click(move |_, _, cx| {
            cx.open_url(&repository_for_click);
        })
    });

    let website_button = agent.website().map(|website| {
        let website = website.clone();
        let website_for_click = website.clone();
        IconButton::new(
            SharedString::from(format!("agent-website-{}", agent.id())),
            IconName::Link,
        )
        .icon_size(IconSize::Small)
        .tooltip(move |_, cx| Tooltip::with_meta("Visit Website", None, website.clone(), cx))
        .on_click(move |_, _, cx| {
            cx.open_url(&website_for_click);
        })
    });

    let license_button = agent.license_url().map(|license_url| {
        let license_url = license_url.clone();
        let license_url_for_click = license_url.clone();
        IconButton::new(
            SharedString::from(format!("agent-license-{}", agent.id())),
            IconName::FileTextOutlined,
        )
        .icon_size(IconSize::Small)
        .tooltip(move |_, cx| {
            Tooltip::with_meta(
                "View License or Terms of Service",
                None,
                license_url.clone(),
                cx,
            )
        })
        .on_click(move |_, _, cx| {
            cx.open_url(&license_url_for_click);
        })
    });

    AgentRegistryCard::new()
        .child(
            h_flex()
                .justify_between()
                .child(
                    h_flex()
                        .gap_2()
                        .child(icon)
                        .child(Headline::new(agent.name().clone()).size(HeadlineSize::Small))
                        .child(Label::new(format!("v{}", agent.version())).color(Color::Muted))
                        .when_some(badge, |this, badge| this.child(badge))
                        .when(!supports_current_platform, |this| {
                            this.child(
                                Label::new("Not supported on this platform")
                                    .size(LabelSize::Small)
                                    .color(Color::Warning),
                            )
                        }),
                )
                .child(actions),
        )
        .child(
            h_flex()
                .gap_2()
                .justify_between()
                .child(
                    Label::new(agent.description().clone())
                        .size(LabelSize::Small)
                        .truncate(),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .child(
                            Label::new(format!("ID: {}", agent.id()))
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        )
                        .when_some(repository_button, |this, button| this.child(button))
                        .when_some(website_button, |this, button| this.child(button))
                        .when_some(license_button, |this, button| this.child(button)),
                ),
        )
        .when_some(notice, |this, (notice, color)| {
            this.child(Label::new(notice).size(LabelSize::Small).color(color))
        })
}

impl Render for AgentRegistryPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(
                v_flex()
                    .p_4()
                    .gap_4()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        h_flex()
                            .w_full()
                            .gap_1p5()
                            .justify_between()
                            .child(Headline::new("ACP Registry").size(HeadlineSize::Large))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .when(self.intercepting_extensions.len() >= 2, |this| {
                                        this.child(
                                            Button::new("extension-order", "Extension Order")
                                                .style(ButtonStyle::Outlined)
                                                .size(ButtonSize::Medium)
                                                .tooltip(Tooltip::text(
                                                    "Order in which intercepting extensions see the messages",
                                                ))
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.open_extension_order(window, cx)
                                                })),
                                        )
                                    })
                                    .child(
                                        Button::new("learn-more", "Learn More")
                                            .style(ButtonStyle::Outlined)
                                            .size(ButtonSize::Medium)
                                            .end_icon(
                                                Icon::new(IconName::ArrowUpRight)
                                                    .size(IconSize::Small)
                                                    .color(Color::Muted),
                                            )
                                            .on_click(move |_, _, cx| {
                                                cx.open_url(&zed_urls::acp_registry_blog(cx))
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .flex_wrap()
                            .gap_2()
                            .child(self.render_search(cx))
                            .child(
                                div().child(
                                    ToggleButtonGroup::single_row(
                                        "registry-kind-buttons",
                                        [
                                            ToggleButtonSimple::new(
                                                "Agents",
                                                cx.listener(|this, _event, _, cx| {
                                                    this.select_kind(RegistryKind::Agents, cx);
                                                }),
                                            ),
                                            ToggleButtonSimple::new(
                                                "Extensions",
                                                cx.listener(|this, _event, _, cx| {
                                                    this.select_kind(RegistryKind::Extensions, cx);
                                                }),
                                            ),
                                        ],
                                    )
                                    .style(ToggleButtonGroupStyle::Outlined)
                                    .size(ToggleButtonGroupSize::Custom(rems_from_px(30_f32)))
                                    .label_size(LabelSize::Default)
                                    .auto_width()
                                    .selected_index(match self.kind {
                                        RegistryKind::Agents => 0,
                                        RegistryKind::Extensions => 1,
                                    })
                                    .into_any_element(),
                                ),
                            )
                            .child(
                                div().child(
                                    ToggleButtonGroup::single_row(
                                        "registry-filter-buttons",
                                        [
                                            ToggleButtonSimple::new(
                                                "All",
                                                cx.listener(|this, _event, _, cx| {
                                                    this.select_filter(RegistryFilter::All, cx);
                                                }),
                                            ),
                                            ToggleButtonSimple::new(
                                                "Installed",
                                                cx.listener(|this, _event, _, cx| {
                                                    this.select_filter(
                                                        RegistryFilter::Installed,
                                                        cx,
                                                    );
                                                }),
                                            ),
                                            ToggleButtonSimple::new(
                                                "Not Installed",
                                                cx.listener(|this, _event, _, cx| {
                                                    this.select_filter(
                                                        RegistryFilter::NotInstalled,
                                                        cx,
                                                    );
                                                }),
                                            ),
                                        ],
                                    )
                                    .style(ToggleButtonGroupStyle::Outlined)
                                    .size(ToggleButtonGroupSize::Custom(rems_from_px(30_f32)))
                                    .label_size(LabelSize::Default)
                                    .auto_width()
                                    .selected_index(match self.filter {
                                        RegistryFilter::All => 0,
                                        RegistryFilter::Installed => 1,
                                        RegistryFilter::NotInstalled => 2,
                                    })
                                    .into_any_element(),
                                ),
                            ),
                    ),
            )
            .child(v_flex().px_4().size_full().overflow_y_hidden().map(|this| {
                let count = self.filtered_registry_indices.len();
                if count == 0 {
                    this.child(self.render_empty_state(cx)).into_any_element()
                } else {
                    let scroll_handle = &self.list;
                    this.child(
                        uniform_list("registry-entries", count, cx.processor(Self::render_agents))
                            .flex_grow_1()
                            .pb_4()
                            .track_scroll(scroll_handle),
                    )
                    .vertical_scrollbar_for(scroll_handle, window, cx)
                    .into_any_element()
                }
            }))
    }
}

/// Orders the intercepting extensions by moving their entries in the settings. With the keyboard,
/// Enter picks the selected extension up, the arrows move it, and Enter puts it down.
struct ExtensionOrderModal {
    page: Entity<AgentRegistryPage>,
    focus_handle: FocusHandle,
    selected: usize,
    moving: Option<AcpExtensionSource>,
    _page_subscription: Subscription,
}

impl ExtensionOrderModal {
    fn new(page: Entity<AgentRegistryPage>, cx: &mut Context<Self>) -> Self {
        Self {
            _page_subscription: cx.observe(&page, |_, _, cx| cx.notify()),
            page,
            focus_handle: cx.focus_handle(),
            selected: 0,
            moving: None,
        }
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(previous) = self.selected.checked_sub(1) {
            self.select(previous, cx);
        }
    }

    fn select_next(&mut self, _: &menu::SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.select(self.selected + 1, cx);
    }

    /// Selects another row, carrying the picked up extension along.
    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.page.read(cx).intercepting_extensions.len() {
            return;
        }
        if let Some(moving) = self.moving.clone() {
            move_extension(moving, index < self.selected, &self.page, cx);
        }
        self.selected = index;
        cx.notify();
    }

    fn confirm(&mut self, _: &menu::Confirm, _: &mut Window, cx: &mut Context<Self>) {
        self.moving = match self.moving {
            Some(_) => None,
            None => self
                .page
                .read(cx)
                .intercepting_extensions
                .get(self.selected)
                .map(|extension| extension.source.clone()),
        };
        cx.notify();
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }
}

/// Swaps an intercepting extension with its neighbour in the chain. The neighbour is found in
/// the settings being written, so that moves made in a row apply to the latest order.
fn move_extension(
    source: AcpExtensionSource,
    up: bool,
    page: &Entity<AgentRegistryPage>,
    cx: &mut App,
) {
    let chained = page
        .read(cx)
        .intercepting_extensions
        .iter()
        .map(|extension| extension.source.clone())
        .collect::<Vec<_>>();
    update_settings_file(<dyn Fs>::global(cx), cx, move |settings, _| {
        if let Some(entries) = settings.acp_extensions.as_mut() {
            swap_with_neighbour(entries, &chained, &source, up);
        }
    });
}

fn swap_with_neighbour(
    entries: &mut [AcpExtensionSettingsContent],
    chained: &[AcpExtensionSource],
    source: &AcpExtensionSource,
    up: bool,
) {
    let chain = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| chained.iter().any(|chained| is_entry_of(entry, chained)))
        .map(|(index, entry)| (index, is_entry_of(entry, source)))
        .collect::<Vec<_>>();
    let Some(position) = chain.iter().position(|(_, is_moving)| *is_moving) else {
        return;
    };
    let neighbour = if up {
        position.checked_sub(1)
    } else {
        Some(position + 1)
    };
    if let (Some((from, _)), Some((to, _))) = (
        chain.get(position),
        neighbour.and_then(|neighbour| chain.get(neighbour)),
    ) {
        entries.swap(*from, *to);
    }
}

fn is_entry_of(entry: &AcpExtensionSettingsContent, source: &AcpExtensionSource) -> bool {
    match source {
        AcpExtensionSource::Registry { id, .. } => entry.registry.as_deref() == Some(id.as_str()),
        AcpExtensionSource::Local { manifest, .. } => {
            entry.registry.is_none() && entry.manifest.as_ref() == Some(manifest)
        }
        AcpExtensionSource::Incomplete => false,
    }
}

impl EventEmitter<DismissEvent> for ExtensionOrderModal {}

impl Focusable for ExtensionOrderModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalView for ExtensionOrderModal {}

impl Render for ExtensionOrderModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let extensions = self.page.read(cx).intercepting_extensions.clone();
        let last = extensions.len().saturating_sub(1);
        let rows = extensions
            .iter()
            .enumerate()
            .map(|(index, extension)| {
                let is_moving = self.moving.as_ref() == Some(&extension.source);
                let move_button = |id: &'static str, icon, tooltip, up: bool, disabled| {
                    let source = extension.source.clone();
                    let page = self.page.clone();
                    IconButton::new((id, index), icon)
                        .icon_size(IconSize::Small)
                        .disabled(disabled)
                        .tooltip(Tooltip::text(tooltip))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            move_extension(source.clone(), up, &page, cx);
                            this.selected = if up {
                                index.saturating_sub(1)
                            } else {
                                index + 1
                            };
                            this.moving = None;
                            cx.notify();
                        }))
                };
                ListItem::new(("extension-order", index))
                    .rounded()
                    .spacing(ListItemSpacing::Sparse)
                    .toggle_state(index == self.selected)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Label::new(format!("{}.", index + 1))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(Label::new(extension.name.clone()))
                            .when(is_moving, |this| {
                                this.child(
                                    Label::new("Moving")
                                        .size(LabelSize::Small)
                                        .color(Color::Accent),
                                )
                            }),
                    )
                    .end_slot(
                        h_flex()
                            .gap_1()
                            .child(move_button(
                                "extension-order-up",
                                IconName::ArrowUp,
                                "Closer to Zed",
                                true,
                                index == 0,
                            ))
                            .child(move_button(
                                "extension-order-down",
                                IconName::ArrowDown,
                                "Closer to the agent",
                                false,
                                index == last,
                            )),
                    )
            })
            .collect::<Vec<_>>();

        v_flex()
            .id("extension-order-modal")
            .key_context("ExtensionOrderModal")
            .w(rems(30.))
            .elevation_3(cx)
            .overflow_hidden()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .child(
                Modal::new("extension-order", None)
                    .header(
                        ModalHeader::new()
                            .headline("Extension Order")
                            .description(
                                "Intercepting extensions see each message in this order: the \
                                 first is closest to Zed, the last closest to the agent. Press \
                                 Enter to pick an extension up, the arrows to move it, and Enter \
                                 to put it down. New connections use this order.",
                            )
                            .show_dismiss_button(true),
                    )
                    .section(Section::new().child(v_flex().pb_1().children(rows))),
            )
    }
}

impl EventEmitter<ItemEvent> for AgentRegistryPage {}

impl Focusable for AgentRegistryPage {
    fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        self.query_editor.read(cx).focus_handle(cx)
    }
}

impl Item for AgentRegistryPage {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        "ACP Registry".into()
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("ACP Registry Page Opened")
    }

    fn show_toolbar(&self) -> bool {
        false
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(workspace::item::ItemEvent)) {
        f(*event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_extension_swaps_with_its_neighbour_in_the_chain_only() {
        let mut entries: Vec<AcpExtensionSettingsContent> = serde_json::from_value(json!([
            { "registry": "first", "level": "intercept" },
            { "registry": "reader", "level": "read" },
            { "manifest": "/second/acp-extension.json", "command": "second" },
        ]))
        .unwrap();
        let first = AcpExtensionSource::Registry {
            id: "first".into(),
            level: Some(AcpExtensionLevel::Intercept),
        };
        let second = AcpExtensionSource::Local {
            manifest: "/second/acp-extension.json".into(),
            command: "second".into(),
            args: Vec::new(),
        };
        let chained = [first.clone(), second.clone()];
        let order = |entries: &[AcpExtensionSettingsContent]| {
            entries
                .iter()
                .map(|entry| entry.registry.clone().unwrap_or_else(|| "second".into()))
                .collect::<Vec<_>>()
        };

        // The read extension in between is skipped.
        swap_with_neighbour(&mut entries, &chained, &first, false);
        assert_eq!(order(&entries), ["second", "reader", "first"]);

        // Nothing moves past either end.
        swap_with_neighbour(&mut entries, &chained, &first, false);
        swap_with_neighbour(&mut entries, &chained, &second, true);
        assert_eq!(order(&entries), ["second", "reader", "first"]);

        swap_with_neighbour(&mut entries, &chained, &second, false);
        assert_eq!(order(&entries), ["first", "reader", "second"]);
    }
}

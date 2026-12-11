use std::path::{Path, PathBuf};

use gpui::{ReadGlobal as _, ScrollHandle, prelude::*};
use project::{AgentRegistryStore, RegistryExtensionLevel};
use serde::Deserialize;
use settings::{AcpExtensionSettingsContent, SettingsStore, update_settings_file};
use ui::{
    AiSettingItem, AiSettingItemSource, AiSettingItemStatus, ContextMenu, ContextMenuEntry,
    Chip, Divider, PopoverMenu, Switch, ToggleState, Tooltip, prelude::*,
};
use util::ResultExt as _;

use crate::SettingsWindow;

/// Identifies an `acp_extensions` entry across settings writes.
#[derive(Clone)]
enum EntryKey {
    Registry(String),
    Manifest(PathBuf),
}

impl EntryKey {
    fn of(entry: &AcpExtensionSettingsContent) -> Option<Self> {
        match (&entry.registry, &entry.manifest) {
            (Some(id), _) => Some(Self::Registry(id.clone())),
            (None, Some(manifest)) => Some(Self::Manifest(manifest.clone())),
            (None, None) => None,
        }
    }

    fn matches(&self, entry: &AcpExtensionSettingsContent) -> bool {
        match self {
            Self::Registry(id) => entry.registry.as_deref() == Some(id.as_str()),
            Self::Manifest(manifest) => {
                entry.registry.is_none() && entry.manifest.as_ref() == Some(manifest)
            }
        }
    }

    fn element_id(&self) -> String {
        match self {
            Self::Registry(id) => id.clone(),
            Self::Manifest(manifest) => manifest.display().to_string(),
        }
    }
}

struct ExtensionRow {
    key: EntryKey,
    name: SharedString,
    icon: Option<SharedString>,
    level: Option<RegistryExtensionLevel>,
    source: AiSettingItemSource,
    enabled: bool,
    fail_closed: bool,
}

impl ExtensionRow {
    /// Whether the extension takes part in the chain of intercepting extensions.
    fn is_in_chain(&self) -> bool {
        self.enabled && self.level == Some(RegistryExtensionLevel::Intercept)
    }
}

fn intercepting_count(extensions: &[ExtensionRow]) -> usize {
    extensions
        .iter()
        .filter(|extension| extension.is_in_chain())
        .count()
}

#[derive(Deserialize)]
struct Manifest {
    id: String,
    name: Option<String>,
    level: String,
}

fn read_manifest(path: &Path) -> Option<Manifest> {
    let text = std::fs::read_to_string(path).log_err()?;
    serde_json::from_str(&text).log_err()
}

pub(crate) fn render_acp_extensions_page(
    settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let extensions = collect_extensions(cx);
    let list = if extensions.is_empty() {
        render_empty_state(cx)
    } else if settings_window.ordering_acp_extensions && intercepting_count(&extensions) >= 2 {
        let chain: Vec<_> = extensions
            .into_iter()
            .filter(|extension| extension.is_in_chain())
            .collect();
        let keys: Vec<_> = chain.iter().map(|extension| extension.key.clone()).collect();
        let count = chain.len();
        v_flex()
            .w_full()
            .gap_1()
            .children(itertools::intersperse_with(
                chain.into_iter().enumerate().map(|(index, extension)| {
                    render_chain_link(index, count, extension, &keys).into_any_element()
                }),
                || Divider::horizontal().into_any_element(),
            ))
            .into_any_element()
    } else {
        v_flex()
            .w_full()
            .gap_1()
            .children(itertools::intersperse_with(
                extensions
                    .into_iter()
                    .map(|extension| render_extension(extension).into_any_element()),
                || Divider::horizontal().into_any_element(),
            ))
            .into_any_element()
    };

    v_flex()
        .id("acp-extensions-page")
        .size_full()
        .pt_2p5()
        .px_8()
        .pb_16()
        .track_scroll(scroll_handle)
        .overflow_y_scroll()
        .child(Label::new("ACP Extensions"))
        .child(
            Label::new(
                "Extensions that read, act on or intercept every external agent's ACP traffic.",
            )
            .size(LabelSize::Small)
            .color(Color::Muted),
        )
        .child(list)
        .into_any_element()
}

fn collect_extensions(cx: &App) -> Vec<ExtensionRow> {
    let Some(entries) = SettingsStore::global(cx)
        .get_content_for_file(settings::SettingsFile::User)
        .and_then(|content| content.acp_extensions.clone())
    else {
        return Vec::new();
    };
    let registry = AgentRegistryStore::try_global(cx);
    entries
        .iter()
        .filter_map(|entry| {
            let key = EntryKey::of(entry)?;
            let enabled = entry.enabled.unwrap_or(true);
            let fail_closed = entry.fail_closed.unwrap_or(false);
            let row = match &key {
                EntryKey::Registry(id) => {
                    let extension = registry.as_ref().and_then(|registry| {
                        registry
                            .read(cx)
                            .extensions()
                            .iter()
                            .find(|extension| extension.id().0.as_ref() == id.as_str())
                            .cloned()
                    });
                    ExtensionRow {
                        name: extension.as_ref().map_or_else(
                            || id.clone().into(),
                            |extension| extension.distribution.name().clone(),
                        ),
                        icon: extension
                            .as_ref()
                            .and_then(|extension| extension.distribution.icon_path().cloned()),
                        level: entry
                            .level
                            .as_deref()
                            .and_then(RegistryExtensionLevel::parse)
                            .or(extension.map(|extension| extension.level)),
                        source: AiSettingItemSource::Registry,
                        key,
                        enabled,
                        fail_closed,
                    }
                }
                EntryKey::Manifest(path) => {
                    let manifest = read_manifest(path);
                    ExtensionRow {
                        name: manifest
                            .as_ref()
                            .map_or_else(
                                || path.display().to_string(),
                                |manifest| {
                                    manifest.name.clone().unwrap_or(manifest.id.clone())
                                },
                            )
                            .into(),
                        icon: None,
                        level: manifest.and_then(|manifest| {
                            RegistryExtensionLevel::parse(&manifest.level)
                        }),
                        source: AiSettingItemSource::Custom,
                        key,
                        enabled,
                        fail_closed,
                    }
                }
            };
            Some(row)
        })
        .collect()
}

fn render_empty_state(cx: &App) -> AnyElement {
    h_flex()
        .p_4()
        .justify_center()
        .border_1()
        .border_dashed()
        .border_color(cx.theme().colors().border.opacity(0.6))
        .rounded_sm()
        .child(
            Label::new("No ACP extensions added yet. Click \"Add Extension\" to get started.")
                .color(Color::Muted)
                .size(LabelSize::Small),
        )
        .into_any_element()
}

fn render_extension(extension: ExtensionRow) -> impl IntoElement {
    let element_id = extension.key.element_id();

    let icon = match extension.icon {
        Some(icon_path) => Icon::from_external_svg(icon_path),
        None => Icon::new(IconName::Sparkle),
    }
    .size(IconSize::Small)
    .color(Color::Muted);

    let enabled_switch = Switch::new(
        SharedString::from(format!("enable-{element_id}")),
        extension.enabled.into(),
    )
    .on_click({
        let key = extension.key.clone();
        move |state, _, cx| {
            let enabled = state == &ToggleState::Selected;
            update_entry(&key, cx, move |entry| entry.enabled = Some(enabled));
        }
    });

    let fail_closed = extension.fail_closed;
    let fail_closed_button = (extension.level == Some(RegistryExtensionLevel::Intercept)).then(|| {
        let (icon, title, meta) = if fail_closed {
            (
                IconName::TextWrap,
                "Fail Closed",
                "If it crashes, the connection to the agent closes.",
            )
        } else {
            (
                IconName::TextUnwrap,
                "Fail Open",
                "If it crashes, messages bypass it.",
            )
        };
        IconButton::new(SharedString::from(format!("fail-closed-{element_id}")), icon)
            .icon_color(Color::Muted)
            .icon_size(IconSize::Small)
            .size(ButtonSize::Medium)
            .tab_index(0isize)
            .tooltip(move |_, cx| Tooltip::with_meta(title, None, meta, cx))
            .on_click({
                let key = extension.key.clone();
                move |_, _, cx| {
                    update_entry(&key, cx, move |entry| entry.fail_closed = Some(!fail_closed));
                }
            })
    });

    let remove_button = IconButton::new(
        SharedString::from(format!("remove-{element_id}")),
        IconName::Trash,
    )
    .icon_color(Color::Muted)
    .icon_size(IconSize::Small)
    .size(ButtonSize::Medium)
    .tab_index(0isize)
    .tooltip(Tooltip::text("Remove Extension"))
    .on_click({
        let key = extension.key.clone();
        move |_, _, cx| {
            let key = key.clone();
            update_settings_file(<dyn fs::Fs>::global(cx), cx, move |settings, _| {
                if let Some(extensions) = settings.acp_extensions.as_mut() {
                    extensions.retain(|entry| !key.matches(entry));
                }
            });
        }
    });

    AiSettingItem::new(
        SharedString::from(format!("acp-extension-{element_id}")),
        extension.name,
        AiSettingItemStatus::Stopped,
        extension.source,
    )
    .icon(icon)
    .when_some(extension.level, |this, level| {
        this.action(
            div()
                .id(SharedString::from(format!("level-{element_id}")))
                .tooltip(move |_, cx| Tooltip::simple(level.description(), cx))
                .child(Chip::new(level.name())),
        )
    })
    .action(enabled_switch)
    .when_some(fail_closed_button, |this, button| this.action(button))
    .action(remove_button)
}


/// An intercepting extension at its place in the chain, which the arrows move.
fn render_chain_link(
    index: usize,
    count: usize,
    extension: ExtensionRow,
    chain: &[EntryKey],
) -> impl IntoElement {
    let element_id = extension.key.element_id();
    let icon = match extension.icon {
        Some(icon_path) => Icon::from_external_svg(icon_path),
        None => Icon::new(IconName::Sparkle),
    }
    .size(IconSize::Small)
    .color(Color::Muted);
    let swap_button = |neighbour: Option<usize>, icon: IconName, name: &str, tooltip: &'static str| {
        let keys = neighbour.and_then(|neighbour| {
            Some((chain.get(index)?.clone(), chain.get(neighbour)?.clone()))
        });
        IconButton::new(SharedString::from(format!("{name}-{element_id}")), icon)
            .icon_color(Color::Muted)
            .icon_size(IconSize::Small)
            .size(ButtonSize::Medium)
            .tab_index(0isize)
            .disabled(keys.is_none())
            .tooltip(Tooltip::text(tooltip))
            .on_click(move |_, _, cx| {
                if let Some((first, second)) = keys.clone() {
                    swap_entries(first, second, cx);
                }
            })
    };
    AiSettingItem::new(
        SharedString::from(format!("acp-extension-link-{element_id}")),
        format!("{}. {}", index + 1, extension.name),
        AiSettingItemStatus::Stopped,
        extension.source,
    )
    .icon(icon)
    .action(swap_button(
        index.checked_sub(1),
        IconName::ArrowUp,
        "closer-to-zed",
        "Closer to Zed",
    ))
    .action(swap_button(
        (index + 1 < count).then_some(index + 1),
        IconName::ArrowDown,
        "closer-to-agent",
        "Closer to the agent",
    ))
}

fn swap_entries(first: EntryKey, second: EntryKey, cx: &mut App) {
    update_settings_file(<dyn fs::Fs>::global(cx), cx, move |settings, _| {
        let Some(extensions) = settings.acp_extensions.as_mut() else {
            return;
        };
        let first = extensions.iter().position(|entry| first.matches(entry));
        let second = extensions.iter().position(|entry| second.matches(entry));
        if let (Some(first), Some(second)) = (first, second) {
            extensions.swap(first, second);
        }
    });
}

fn update_entry(
    key: &EntryKey,
    cx: &mut App,
    update: impl Fn(&mut AcpExtensionSettingsContent) + Send + Sync + 'static,
) {
    let key = key.clone();
    update_settings_file(<dyn fs::Fs>::global(cx), cx, move |settings, _| {
        for entry in settings.acp_extensions.iter_mut().flatten() {
            if key.matches(entry) {
                update(entry);
            }
        }
    });
}

pub(crate) fn render_acp_extensions_actions(
    settings_window: &SettingsWindow,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let original_window = settings_window.original_window;
    let ordering = settings_window.ordering_acp_extensions;
    let settings_window = cx.entity().downgrade();
    let dispatch = move |action: Box<dyn gpui::Action>, cx: &mut App| {
        if let Some(original_window) = original_window {
            cx.activate(true);
            original_window
                .update(cx, |_, window, cx| {
                    window.activate_window();
                    window.dispatch_action(action, cx);
                })
                .log_err();
        }
    };

    let popover = PopoverMenu::new("add-acp-extension-popover")
        .trigger(
            Button::new("add-acp-extension", "Add Extension")
                .style(ButtonStyle::Outlined)
                .start_icon(
                    Icon::new(IconName::Plus)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .label_size(LabelSize::Small),
        )
        .anchor(gpui::Anchor::TopRight)
        .menu(move |window, cx| {
            let settings_window = settings_window.clone();
            Some(ContextMenu::build(window, cx, move |menu, _window, _cx| {
                menu.entry("Install from Registry", None, move |_window, cx| {
                    dispatch(Box::new(zed_actions::AcpExtensions), cx)
                })
                .entry("Add Custom Extension", None, move |window, cx| {
                    settings_window
                        .update(cx, |this, cx| this.open_current_settings_file(window, cx))
                        .log_err();
                })
                .separator()
                .header("Learn More")
                .item(
                    ContextMenuEntry::new("ACP Extensions Spec")
                        .icon(IconName::ArrowUpRight)
                        .icon_color(Color::Muted)
                        .icon_position(IconPosition::End)
                        .handler(|_window, cx| {
                            cx.open_url("https://github.com/gdelaunay/acp-extensions")
                        }),
                )
            }))
        });

    let show_order = intercepting_count(&collect_extensions(cx)) >= 2;
    h_flex()
        .gap_2()
        .when(show_order, |this| {
            this.child(
                Button::new("acp-extension-order", "Order")
                    .style(ButtonStyle::OutlinedGhost)
                    .label_size(LabelSize::Small)
                    .start_icon(
                        Icon::new(IconName::ListTree)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .toggle_state(ordering)
                    .tooltip(Tooltip::text("Order of the Intercepting Extensions"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.ordering_acp_extensions = !this.ordering_acp_extensions;
                        cx.notify();
                    })),
            )
        })
        .child(popover)
}

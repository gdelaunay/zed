use std::path::{Path, PathBuf};

use gpui::{ReadGlobal as _, ScrollHandle, prelude::*};
use settings::{
    AcpExtensionOnFailure, AcpExtensionSettingsContent, SettingsStore, update_settings_file,
};
use ui::{
    AiSettingItem, AiSettingItemSource, AiSettingItemStatus, Divider, Switch, ToggleState, Tooltip,
    prelude::*,
};

use crate::SettingsWindow;

struct ExtensionRow {
    key: ExtensionKey,
    enabled: bool,
    closes_on_failure: bool,
}

/// What identifies an entry of the `acp_extensions` setting.
#[derive(Clone, PartialEq)]
struct ExtensionKey {
    registry: Option<String>,
    manifest: Option<PathBuf>,
}

impl ExtensionKey {
    fn of(entry: &AcpExtensionSettingsContent) -> Self {
        Self {
            registry: entry.registry.clone(),
            manifest: entry.manifest.clone(),
        }
    }

    /// The registry id, or a local extension's folder name: rendering must not read the
    /// manifest from disk.
    fn name(&self) -> SharedString {
        match (&self.registry, &self.manifest) {
            (Some(id), _) => id.clone().into(),
            (None, Some(manifest)) => display_name(manifest),
            (None, None) => SharedString::new_static("Incomplete entry"),
        }
    }

    fn element_id(&self) -> String {
        match (&self.registry, &self.manifest) {
            (Some(id), _) => format!("registry-{id}"),
            (None, Some(manifest)) => manifest.display().to_string(),
            (None, None) => "incomplete".to_string(),
        }
    }
}

fn display_name(manifest: &Path) -> SharedString {
    manifest
        .parent()
        .and_then(Path::file_name)
        .map_or_else(
            || manifest.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        )
        .into()
}

pub(crate) fn render_acp_extensions_page(
    _settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let extensions = collect_extensions(cx);
    let list = if extensions.is_empty() {
        render_empty_state(cx)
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
                "Programs that observe, act on, or intercept every external agent's ACP traffic.",
            )
            .size(LabelSize::Small)
            .color(Color::Muted),
        )
        .child(list)
        .into_any_element()
}

fn collect_extensions(cx: &App) -> Vec<ExtensionRow> {
    SettingsStore::global(cx)
        .get_content_for_file(settings::SettingsFile::User)
        .and_then(|content| content.acp_extensions.as_ref())
        .into_iter()
        .flatten()
        .map(|entry| ExtensionRow {
            key: ExtensionKey::of(entry),
            enabled: entry.enabled.unwrap_or(true),
            closes_on_failure: entry.on_failure == Some(AcpExtensionOnFailure::Close),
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

    let enabled_switch = Switch::new(
        SharedString::from(format!("enable-{element_id}")),
        extension.enabled.into(),
    )
    .on_click({
        let key = extension.key.clone();
        move |state, _, cx| {
            let enabled = state == &ToggleState::Selected;
            let key = key.clone();
            update_settings_file(<dyn fs::Fs>::global(cx), cx, move |settings, _| {
                for entry in settings.acp_extensions.iter_mut().flatten() {
                    if ExtensionKey::of(entry) == key {
                        entry.enabled = Some(enabled);
                    }
                }
            });
        }
    });

    let on_failure_button = IconButton::new(
        SharedString::from(format!("on-failure-{element_id}")),
        IconName::Lock,
    )
    .icon_size(IconSize::Small)
    .size(ButtonSize::Medium)
    .toggle_state(extension.closes_on_failure)
    .selected_icon_color(Color::Accent)
    .tab_index(0isize)
    .tooltip(Tooltip::text(if extension.closes_on_failure {
        "The connection closes if this extension fails"
    } else {
        "The agent goes on without this extension if it fails"
    }))
    .on_click({
        let key = extension.key.clone();
        let on_failure = if extension.closes_on_failure {
            AcpExtensionOnFailure::Bypass
        } else {
            AcpExtensionOnFailure::Close
        };
        move |_, _, cx| {
            let key = key.clone();
            update_settings_file(<dyn fs::Fs>::global(cx), cx, move |settings, _| {
                for entry in settings.acp_extensions.iter_mut().flatten() {
                    if ExtensionKey::of(entry) == key {
                        entry.on_failure = Some(on_failure);
                    }
                }
            });
        }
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
                    extensions.retain(|entry| ExtensionKey::of(entry) != key);
                }
            });
        }
    });

    AiSettingItem::new(
        SharedString::from(format!("acp-extension-{element_id}")),
        extension.key.name(),
        AiSettingItemStatus::Stopped,
        AiSettingItemSource::Custom,
    )
    .icon(
        Icon::new(IconName::Sparkle)
            .size(IconSize::Small)
            .color(Color::Muted),
    )
    .action(on_failure_button)
    .action(enabled_switch)
    .action(remove_button)
}

/// Extensions are added in the settings file, which the button opens.
pub(crate) fn render_add_acp_extension_button(
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    Button::new("add-acp-extension", "Add Extension")
        .style(ButtonStyle::Outlined)
        .start_icon(
            Icon::new(IconName::Plus)
                .size(IconSize::Small)
                .color(Color::Muted),
        )
        .label_size(LabelSize::Small)
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_current_settings_file(window, cx);
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_extension_is_named_after_its_folder() {
        assert_eq!(
            display_name(Path::new("/extensions/acp-trace/acp-extension.json")),
            "acp-trace"
        );
        assert_eq!(
            display_name(Path::new("acp-extension.json")),
            "acp-extension.json"
        );
    }
}

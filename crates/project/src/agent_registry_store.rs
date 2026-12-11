use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use collections::HashMap;
use fs::Fs;
use futures::{AsyncReadExt, future::join_all};
use gpui::{
    App, AppContext as _, BackgroundExecutor, Context, Entity, FutureExt as _, Global,
    SharedString, Task, TaskExt,
};
use http_client::{AsyncBody, HttpClient, StatusCode};
use serde::Deserialize;
use settings::{RegisterSetting, Settings};
use util::ResultExt;

use crate::{AgentId, DisableAiSettings};

#[derive(Clone, Debug, RegisterSetting)]
pub struct AcpRegistrySettings {
    pub url: String,
}

impl Settings for AcpRegistrySettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self {
            url: content.acp_registry_url.clone().unwrap_or_default(),
        }
    }
}

const REFRESH_THROTTLE_DURATION: Duration = Duration::from_secs(60 * 60);
// Bound the full request lifecycle, including response body reads; the shared
// HTTP client only has a connect timeout.
const REGISTRY_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const REGISTRY_ICON_FETCH_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub struct RegistryAgentMetadata {
    pub id: AgentId,
    pub name: SharedString,
    pub description: SharedString,
    pub version: SharedString,
    pub repository: Option<SharedString>,
    pub website: Option<SharedString>,
    pub license_url: Option<SharedString>,
    pub icon_path: Option<SharedString>,
}

#[derive(Clone, Debug)]
pub struct RegistryBinaryAgent {
    pub metadata: RegistryAgentMetadata,
    pub targets: HashMap<String, RegistryTargetConfig>,
    pub supports_current_platform: bool,
}

#[derive(Clone, Debug)]
pub struct RegistryNpxAgent {
    pub metadata: RegistryAgentMetadata,
    pub package: SharedString,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
}

#[derive(Clone, Debug)]
pub enum RegistryAgent {
    Binary(RegistryBinaryAgent),
    Npx(RegistryNpxAgent),
}

impl RegistryAgent {
    pub fn metadata(&self) -> &RegistryAgentMetadata {
        match self {
            RegistryAgent::Binary(agent) => &agent.metadata,
            RegistryAgent::Npx(agent) => &agent.metadata,
        }
    }

    pub fn id(&self) -> &AgentId {
        &self.metadata().id
    }

    pub fn name(&self) -> &SharedString {
        &self.metadata().name
    }

    pub fn description(&self) -> &SharedString {
        &self.metadata().description
    }

    pub fn version(&self) -> &SharedString {
        &self.metadata().version
    }

    pub fn repository(&self) -> Option<&SharedString> {
        self.metadata().repository.as_ref()
    }

    pub fn website(&self) -> Option<&SharedString> {
        self.metadata().website.as_ref()
    }

    pub fn license_url(&self) -> Option<&SharedString> {
        self.metadata().license_url.as_ref()
    }

    pub fn icon_path(&self) -> Option<&SharedString> {
        self.metadata().icon_path.as_ref()
    }

    pub fn supports_current_platform(&self) -> bool {
        match self {
            RegistryAgent::Binary(agent) => agent.supports_current_platform,
            RegistryAgent::Npx(_) => true,
        }
    }
}

/// In increasing order of what the extension may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RegistryExtensionLevel {
    Read,
    Act,
    Intercept,
}

impl RegistryExtensionLevel {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "read" => Some(Self::Read),
            "act" => Some(Self::Act),
            "intercept" => Some(Self::Intercept),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Act => "act",
            Self::Intercept => "intercept",
        }
    }

    /// What the level lets an extension do, for the user.
    pub fn description(self) -> &'static str {
        match self {
            Self::Read => {
                "Sees every message between Zed and the agent, including your prompts, the \
                 agent's answers and the files it reads."
            }
            Self::Act => {
                "Sees every message between Zed and the agent, and can send its own: prompt \
                 the agent and answer its permission requests on your behalf."
            }
            Self::Intercept => {
                "Sees every message between Zed and the agent, and can change or block any of \
                 them before they arrive."
            }
        }
    }
}

/// An ACP extension from the registry, distributed like an agent.
#[derive(Clone, Debug)]
pub struct RegistryExtension {
    pub level: RegistryExtensionLevel,
    pub distribution: RegistryAgent,
}

impl RegistryExtension {
    pub fn id(&self) -> &AgentId {
        self.distribution.id()
    }
}

#[derive(Clone, Debug)]
pub struct RegistryTargetConfig {
    pub archive: String,
    pub cmd: String,
    pub args: Vec<String>,
    pub sha256: Option<String>,
    pub env: HashMap<String, String>,
}

struct GlobalAgentRegistryStore(Entity<AgentRegistryStore>);

impl Global for GlobalAgentRegistryStore {}

pub struct AgentRegistryStore {
    fs: Arc<dyn Fs>,
    http_client: Arc<dyn HttpClient>,
    agents: Vec<RegistryAgent>,
    extensions: Vec<RegistryExtension>,
    is_fetching: bool,
    is_loading_cache: bool,
    fetch_error: Option<SharedString>,
    pending_refresh: Option<Task<()>>,
    last_refresh: Option<Instant>,
}

impl AgentRegistryStore {
    /// Initialize the global AgentRegistryStore.
    ///
    /// This loads the cached registry from disk. If the cache is empty but there
    /// are registry agents configured in settings, it will trigger a network fetch.
    /// Otherwise, call `refresh()` explicitly when you need fresh data
    /// (e.g., when opening the Agent Registry page).
    pub fn init_global(
        cx: &mut App,
        fs: Arc<dyn Fs>,
        http_client: Arc<dyn HttpClient>,
    ) -> Entity<Self> {
        if let Some(store) = Self::try_global(cx) {
            return store;
        }

        let store = cx.new(|cx| Self::new(fs, http_client, cx));
        cx.set_global(GlobalAgentRegistryStore(store.clone()));

        store.update(cx, |store, cx| {
            if store.agents.is_empty() {
                store.refresh(cx);
            }
        });

        store
    }

    pub fn global(cx: &App) -> Entity<Self> {
        cx.global::<GlobalAgentRegistryStore>().0.clone()
    }

    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalAgentRegistryStore>()
            .map(|store| store.0.clone())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn init_test_global(cx: &mut App, agents: Vec<RegistryAgent>) -> Entity<Self> {
        let fs: Arc<dyn Fs> = fs::FakeFs::new(cx.background_executor().clone());
        let store = cx.new(|_cx| Self {
            fs,
            http_client: http_client::FakeHttpClient::with_404_response(),
            agents,
            extensions: Vec::new(),
            is_fetching: false,
            is_loading_cache: false,
            fetch_error: None,
            pending_refresh: None,
            last_refresh: None,
        });
        cx.set_global(GlobalAgentRegistryStore(store.clone()));
        store
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_agents(&mut self, agents: Vec<RegistryAgent>, cx: &mut Context<Self>) {
        self.agents = agents;
        cx.notify();
    }

    pub fn agents(&self) -> &[RegistryAgent] {
        &self.agents
    }

    pub fn extensions(&self) -> &[RegistryExtension] {
        &self.extensions
    }

    pub fn agent(&self, id: &AgentId) -> Option<&RegistryAgent> {
        self.agents.iter().find(|agent| agent.id() == id)
    }

    pub fn is_fetching(&self) -> bool {
        self.is_fetching
    }

    /// Whether the registry is being read from the cache or fetched.
    pub fn is_loading(&self) -> bool {
        self.is_fetching || self.is_loading_cache
    }

    pub fn fetch_error(&self) -> Option<SharedString> {
        self.fetch_error.clone()
    }

    /// Refresh the registry from the network.
    ///
    /// This will fetch the latest registry data and update the cache.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.pending_refresh.is_some() {
            return;
        }

        if DisableAiSettings::get_global(cx).disable_ai {
            return;
        }

        self.is_fetching = true;
        self.fetch_error = None;
        self.last_refresh = Some(Instant::now());
        cx.notify();

        let fs = self.fs.clone();
        let http_client = self.http_client.clone();
        let executor = cx.background_executor().clone();
        let url = AcpRegistrySettings::get_global(cx).url.clone();

        self.pending_refresh = Some(cx.spawn(async move |this, cx| {
            let result = match fetch_registry_index(http_client.clone(), &url, &executor).await {
                Ok(data) => {
                    build_registry(
                        fs.clone(),
                        http_client,
                        data.index,
                        data.raw_body,
                        true,
                        &executor,
                    )
                    .await
                }
                Err(error) => {
                    log::error!("AgentRegistryStore::refresh: fetch failed: {error:#}");
                    Err(error)
                }
            };

            this.update(cx, |this, cx| {
                this.pending_refresh = None;
                this.is_fetching = false;
                match result {
                    Ok((agents, extensions)) => {
                        this.agents = agents;
                        this.extensions = extensions;
                        this.fetch_error = None;
                    }
                    Err(error) => {
                        this.fetch_error = Some(SharedString::from(format!("{error:#}")));
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Refresh the registry if it hasn't been refreshed recently.
    ///
    /// This is useful to call when using a registry-based agent to check for
    /// updates without making too many network requests. The refresh is
    /// throttled to at most once per hour.
    pub fn refresh_if_stale(&mut self, cx: &mut Context<Self>) {
        let should_refresh = self
            .last_refresh
            .map(|last| last.elapsed() >= REFRESH_THROTTLE_DURATION)
            .unwrap_or(true);

        if should_refresh {
            self.refresh(cx);
        }
    }

    fn new(fs: Arc<dyn Fs>, http_client: Arc<dyn HttpClient>, cx: &mut Context<Self>) -> Self {
        let mut store = Self {
            fs: fs.clone(),
            http_client,
            agents: Vec::new(),
            extensions: Vec::new(),
            is_fetching: false,
            is_loading_cache: false,
            fetch_error: None,
            pending_refresh: None,
            last_refresh: None,
        };

        store.load_cached_registry(fs, store.http_client.clone(), cx);

        store
    }

    fn load_cached_registry(
        &mut self,
        fs: Arc<dyn Fs>,
        http_client: Arc<dyn HttpClient>,
        cx: &mut Context<Self>,
    ) {
        if DisableAiSettings::get_global(cx).disable_ai {
            return;
        }

        self.is_loading_cache = true;
        cx.spawn(async move |this, cx| -> Result<()> {
            let executor = cx.background_executor().clone();
            let loaded = async {
                let cache_path = registry_cache_path();
                if !fs.is_file(&cache_path).await {
                    return Ok(None);
                }

                let bytes = fs
                    .load_bytes(&cache_path)
                    .await
                    .context("reading cached registry")?;
                let index: RegistryIndex =
                    serde_json::from_slice(&bytes).context("parsing cached registry")?;

                build_registry(fs, http_client, index, bytes, false, &executor)
                    .await
                    .map(Some)
            }
            .await;
            let (registry, result) = match loaded {
                Ok(registry) => (registry, Ok(())),
                Err(error) => (None, Err(error)),
            };

            this.update(cx, |this, cx| {
                this.is_loading_cache = false;
                if let Some((agents, extensions)) = registry {
                    this.agents = agents;
                    this.extensions = extensions;
                }
                cx.notify();
            })?;

            result
        })
        .detach_and_log_err(cx);
    }
}

struct RegistryFetchResult {
    index: RegistryIndex,
    raw_body: Vec<u8>,
}

async fn fetch_registry_index(
    http_client: Arc<dyn HttpClient>,
    url: &str,
    executor: &BackgroundExecutor,
) -> Result<RegistryFetchResult> {
    let (status, body) = fetch_url_body(http_client, url, REGISTRY_FETCH_TIMEOUT, executor)
        .await
        .context("fetching ACP registry")?;

    if status.is_client_error() {
        let text = String::from_utf8_lossy(body.as_slice());
        bail!(
            "registry status error {}, response: {text:?}",
            status.as_u16()
        );
    }

    let index: RegistryIndex = serde_json::from_slice(&body).context("parsing ACP registry")?;
    Ok(RegistryFetchResult {
        index,
        raw_body: body,
    })
}

async fn build_registry(
    fs: Arc<dyn Fs>,
    http_client: Arc<dyn HttpClient>,
    index: RegistryIndex,
    raw_body: Vec<u8>,
    update_cache: bool,
    executor: &BackgroundExecutor,
) -> Result<(Vec<RegistryAgent>, Vec<RegistryExtension>)> {
    let cache_dir = registry_cache_dir();
    fs.create_dir(&cache_dir).await?;

    let cache_path = cache_dir.join("registry.json");
    if update_cache {
        fs.write(&cache_path, &raw_body).await?;
    }

    let icons_dir = cache_dir.join("icons");
    let extension_icons_dir = icons_dir.join("extensions");
    if update_cache {
        fs.create_dir(&extension_icons_dir).await?;
    }

    let current_platform_keys = current_platform_keys().await;
    let extension_entries: Vec<&RegistryEntry> = index
        .extensions
        .iter()
        .map(|extension| &extension.entry)
        .collect();
    let (icon_paths, extension_icon_paths) = futures::join!(
        resolve_icon_paths(
            index.agents.iter().collect(),
            "",
            &icons_dir,
            update_cache,
            fs.clone(),
            http_client.clone(),
            executor,
        ),
        resolve_icon_paths(
            extension_entries,
            "extensions/",
            &extension_icons_dir,
            update_cache,
            fs.clone(),
            http_client.clone(),
            executor,
        ),
    );

    let agents = index
        .agents
        .into_iter()
        .zip(icon_paths)
        .filter_map(|(entry, icon_path)| {
            build_registry_entry(entry, icon_path, current_platform_keys)
        })
        .collect();
    let extensions = index
        .extensions
        .into_iter()
        .zip(extension_icon_paths)
        .filter_map(|(extension, icon_path)| {
            let Some(level) = RegistryExtensionLevel::parse(&extension.level) else {
                log::warn!(
                    "ACP registry extension {} has an unknown level {}",
                    extension.entry.id,
                    extension.level
                );
                return None;
            };
            let distribution =
                build_registry_entry(extension.entry, icon_path, current_platform_keys)?;
            Some(RegistryExtension {
                level,
                distribution,
            })
        })
        .collect();

    Ok((agents, extensions))
}

/// An entry with the distribution that best fits this platform, if it has one.
fn build_registry_entry(
    entry: RegistryEntry,
    icon_path: Option<SharedString>,
    current_platform_keys: &[&str],
) -> Option<RegistryAgent> {
    let metadata = RegistryAgentMetadata {
        id: AgentId::new(entry.id),
        name: entry.name.into(),
        description: entry.description.into(),
        version: entry.version.into(),
        repository: entry.repository.map(Into::into),
        website: entry.website.map(Into::into),
        license_url: entry.license_url.map(Into::into),
        icon_path,
    };

    let binary_agent = entry.distribution.binary.as_ref().and_then(|binary| {
        if binary.is_empty() {
            return None;
        }

        let mut targets = HashMap::default();
        for (platform, target) in binary.iter() {
            targets.insert(
                platform.clone(),
                RegistryTargetConfig {
                    archive: target.archive.clone(),
                    cmd: target.cmd.clone(),
                    args: target.args.clone(),
                    sha256: target.sha256.clone(),
                    env: target.env.clone(),
                },
            );
        }

        let supports_current_platform = current_platform_keys
            .iter()
            .any(|platform_key| targets.contains_key(*platform_key));

        Some(RegistryBinaryAgent {
            metadata: metadata.clone(),
            targets,
            supports_current_platform,
        })
    });

    let npx_agent = entry.distribution.npx.as_ref().map(|npx| RegistryNpxAgent {
        metadata: metadata.clone(),
        package: npx.package.clone().into(),
        args: npx.args.clone(),
        env: npx.env.clone(),
    });

    match (binary_agent, npx_agent) {
        (Some(binary_agent), Some(npx_agent)) => {
            if binary_agent.supports_current_platform {
                Some(RegistryAgent::Binary(binary_agent))
            } else {
                Some(RegistryAgent::Npx(npx_agent))
            }
        }
        (Some(binary_agent), None) => Some(RegistryAgent::Binary(binary_agent)),
        (None, Some(npx_agent)) => Some(RegistryAgent::Npx(npx_agent)),
        (None, None) => None,
    }
}

/// `directory`: where the entries live in the registry repository, for relative icon paths.
async fn resolve_icon_paths(
    entries: Vec<&RegistryEntry>,
    directory: &str,
    icons_dir: &Path,
    update_cache: bool,
    fs: Arc<dyn Fs>,
    http_client: Arc<dyn HttpClient>,
    executor: &BackgroundExecutor,
) -> Vec<Option<SharedString>> {
    join_all(entries.into_iter().map(|entry| {
        let fs = fs.clone();
        let http_client = http_client.clone();
        async move {
            resolve_icon_path(
                entry,
                directory,
                icons_dir,
                update_cache,
                fs,
                http_client,
                executor,
            )
            .await
            .log_err()
            .flatten()
        }
    }))
    .await
}

async fn resolve_icon_path(
    entry: &RegistryEntry,
    directory: &str,
    icons_dir: &Path,
    update_cache: bool,
    fs: Arc<dyn Fs>,
    http_client: Arc<dyn HttpClient>,
    executor: &BackgroundExecutor,
) -> Result<Option<SharedString>> {
    let icon_url = resolve_icon_url(entry, directory);
    let Some(icon_url) = icon_url else {
        return Ok(None);
    };

    let icon_path = icons_dir.join(format!("{}.svg", entry.id));
    if update_cache && !fs.is_file(&icon_path).await {
        if let Err(error) =
            download_icon(fs.clone(), http_client, &icon_url, &icon_path, executor).await
        {
            log::warn!(
                "Failed to download ACP registry icon for {}: {error:#}",
                entry.id
            );
        }
    }

    if fs.is_file(&icon_path).await {
        Ok(Some(SharedString::from(
            icon_path.to_string_lossy().into_owned(),
        )))
    } else {
        Ok(None)
    }
}

async fn download_icon(
    fs: Arc<dyn Fs>,
    http_client: Arc<dyn HttpClient>,
    icon_url: &str,
    icon_path: &Path,
    executor: &BackgroundExecutor,
) -> Result<()> {
    let (status, body) =
        fetch_url_body(http_client, icon_url, REGISTRY_ICON_FETCH_TIMEOUT, executor)
            .await
            .with_context(|| format!("fetching icon {icon_url}"))?;

    if status.is_client_error() {
        let text = String::from_utf8_lossy(body.as_slice());
        bail!("icon status error {}, response: {text:?}", status.as_u16());
    }

    fs.write(icon_path, &body).await?;
    Ok(())
}

async fn fetch_url_body(
    http_client: Arc<dyn HttpClient>,
    url: &str,
    timeout: Duration,
    executor: &BackgroundExecutor,
) -> Result<(StatusCode, Vec<u8>)> {
    async {
        let mut response = http_client
            .get(url, AsyncBody::default(), true)
            .await
            .with_context(|| format!("requesting {url}"))?;

        let status = response.status();
        let mut body = Vec::new();
        response
            .body_mut()
            .read_to_end(&mut body)
            .await
            .with_context(|| format!("reading response from {url}"))?;

        Ok((status, body))
    }
    .with_timeout(timeout, executor)
    .await
    .map_err(|_| {
        anyhow!(
            "timed out after {}s while fetching {url}",
            timeout.as_secs()
        )
    })?
}

fn resolve_icon_url(entry: &RegistryEntry, directory: &str) -> Option<String> {
    let icon = entry.icon.as_ref()?;
    if icon.starts_with("https://") || icon.starts_with("http://") {
        return Some(icon.to_string());
    }

    let relative_icon = icon.trim_start_matches("./");
    Some(format!(
        "https://raw.githubusercontent.com/agentclientprotocol/registry/main/{directory}{}/{relative_icon}",
        entry.id
    ))
}

/// Registry platform keys for the current host, in order of preference.
pub(crate) async fn current_platform_keys() -> &'static [&'static str] {
    // The probe spawns a process and reads the real filesystem, which the
    // deterministic test scheduler can't drive, so tests assume glibc.
    let prefers_musl = cfg_select! {
        all(target_os = "linux", not(any(test, feature = "test-support"))) => {
            util::libc_type::host_libc_type().await == util::libc_type::LibcType::Musl
        }
        _ => false,
    };

    platform_keys(std::env::consts::OS, std::env::consts::ARCH, prefers_musl)
}

fn platform_keys(os: &str, arch: &str, prefers_musl: bool) -> &'static [&'static str] {
    match (os, arch, prefers_musl) {
        ("macos", "aarch64", _) => &["darwin-aarch64"],
        ("macos", "x86_64", _) => &["darwin-x86_64"],
        ("windows", "aarch64", _) => &["windows-aarch64"],
        ("windows", "x86_64", _) => &["windows-x86_64"],
        ("linux", "aarch64", false) => &["linux-aarch64"],
        ("linux", "x86_64", false) => &["linux-x86_64"],
        // Not every agent publishes a musl build, and the glibc one may still
        // run through a compatibility layer, so keep it as a fallback.
        ("linux", "aarch64", true) => &["linux-aarch64-musl", "linux-aarch64"],
        ("linux", "x86_64", true) => &["linux-x86_64-musl", "linux-x86_64"],
        _ => &[],
    }
}

fn registry_cache_dir() -> PathBuf {
    paths::external_agents_dir().join("registry")
}

fn registry_cache_path() -> PathBuf {
    registry_cache_dir().join("registry.json")
}

#[derive(Deserialize)]
struct RegistryIndex {
    #[serde(rename = "version")]
    _version: String,
    agents: Vec<RegistryEntry>,
    #[serde(default)]
    extensions: Vec<RegistryExtensionEntry>,
}

#[derive(Deserialize)]
struct RegistryExtensionEntry {
    #[serde(flatten)]
    entry: RegistryEntry,
    level: String,
}

#[derive(Deserialize)]
struct RegistryEntry {
    id: String,
    name: String,
    version: String,
    description: String,
    #[serde(default)]
    repository: Option<String>,
    #[serde(default)]
    website: Option<String>,
    #[serde(default)]
    license_url: Option<String>,
    #[serde(default)]
    icon: Option<String>,
    distribution: RegistryDistribution,
}

#[derive(Deserialize)]
struct RegistryDistribution {
    #[serde(default)]
    binary: Option<HashMap<String, RegistryBinaryTarget>>,
    #[serde(default)]
    npx: Option<RegistryNpxDistribution>,
}

#[derive(Deserialize)]
struct RegistryBinaryTarget {
    archive: String,
    cmd: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    env: HashMap<String, String>,
}

#[derive(Deserialize)]
struct RegistryNpxDistribution {
    package: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: HashMap<String, String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions_are_read_with_their_level() {
        let index: RegistryIndex = serde_json::from_value(serde_json::json!({
            "version": "1.0.0",
            "agents": [],
            "extensions": [
                {
                    "id": "trace",
                    "name": "Trace",
                    "version": "1.0.0",
                    "description": "Records the flow",
                    "icon": "./icon.svg",
                    "level": "read",
                    "distribution": { "npx": { "package": "trace" } },
                },
                {
                    "id": "future",
                    "name": "Future",
                    "version": "1.0.0",
                    "description": "Unknown level",
                    "level": "rewrite",
                    "distribution": { "npx": { "package": "future" } },
                },
            ],
        }))
        .expect("valid index");
        let [trace, future] = index.extensions.as_slice() else {
            panic!("expected two extensions");
        };
        assert_eq!(trace.entry.id, "trace");
        assert_eq!(trace.level, "read");
        assert_eq!(future.level, "rewrite");
        assert_eq!(
            resolve_icon_url(&trace.entry, "extensions/").as_deref(),
            Some(
                "https://raw.githubusercontent.com/agentclientprotocol/registry/main/extensions/trace/icon.svg"
            )
        );

        let without: RegistryIndex =
            serde_json::from_value(serde_json::json!({ "version": "1.0.0", "agents": [] }))
                .expect("valid index");
        assert!(without.extensions.is_empty());
    }

    #[test]
    fn test_platform_keys() {
        assert_eq!(platform_keys("macos", "aarch64", false), ["darwin-aarch64"]);
        assert_eq!(
            platform_keys("windows", "x86_64", false),
            ["windows-x86_64"]
        );
        assert_eq!(platform_keys("linux", "x86_64", false), ["linux-x86_64"]);
        assert_eq!(
            platform_keys("linux", "aarch64", true),
            ["linux-aarch64-musl", "linux-aarch64"]
        );
        assert_eq!(platform_keys("macos", "aarch64", true), ["darwin-aarch64"]);
        assert!(platform_keys("freebsd", "x86_64", false).is_empty());
        assert!(platform_keys("linux", "riscv64", false).is_empty());
    }
}

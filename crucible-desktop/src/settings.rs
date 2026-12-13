//! The app's own settings, in `~/.config/crucible-playbooks/config.toml`.
//!
//! The sans is the theme's Inter. The mono slot and the log fonts are the theme's IBM Plex Mono (OFL)
//! or a font read from this machine's font store at startup; no proprietary font is ever bundled.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use rune::tok::Family;
use serde::{Deserialize, Serialize};

use crate::editor::Editor;
use crate::profile::Profile;
use crate::runs::Range;
use crate::workspace::{Columns, Rails, Workspace};

/// The colours the app paints with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Theme {
    #[default]
    Graphite,
    Midnight,
    Ember,
    Moss,
    System,
    Portal,
    Catalog,
}

impl Theme {
    pub const ALL: [Theme; 7] = [
        Theme::Graphite,
        Theme::Midnight,
        Theme::Ember,
        Theme::Moss,
        Theme::System,
        Theme::Portal,
        Theme::Catalog,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Theme::Graphite => "Graphite",
            Theme::Midnight => "Midnight",
            Theme::Ember => "Ember",
            Theme::Moss => "Moss",
            Theme::System => "System",
            Theme::Portal => "Portal",
            Theme::Catalog => "Catalog",
        }
    }
}

/// Light or dark, or whichever the system is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

impl Appearance {
    pub const ALL: [Appearance; 3] = [Appearance::System, Appearance::Light, Appearance::Dark];

    pub fn label(self) -> &'static str {
        match self {
            Appearance::System => "System",
            Appearance::Light => "Light",
            Appearance::Dark => "Dark",
        }
    }

    pub fn dark(self, system_dark: bool) -> bool {
        match self {
            Appearance::System => system_dark,
            Appearance::Light => false,
            Appearance::Dark => true,
        }
    }
}

/// The zooms the app steps between, smallest first.
pub const ZOOMS: [f32; 7] = [0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5];

/// The zoom one step in `direction` (+1 in, -1 out) from `zoom`, staying on [`ZOOMS`].
pub fn zoom_step(zoom: f32, direction: i32) -> f32 {
    let next = match ZOOMS.iter().position(|z| (z - zoom).abs() < 0.01) {
        Some(at) => at as i32 + direction,
        None => {
            let below = ZOOMS.iter().filter(|z| **z < zoom).count() as i32;
            if direction > 0 { below } else { below - 1 }
        }
    }
    .clamp(0, ZOOMS.len() as i32 - 1);
    ZOOMS[next as usize]
}

/// How large the app sets its text, from the theme's own sizes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TextSize {
    Small,
    #[default]
    Default,
    Large,
    Larger,
}

impl TextSize {
    pub const ALL: [TextSize; 4] = [
        TextSize::Small,
        TextSize::Default,
        TextSize::Large,
        TextSize::Larger,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TextSize::Small => "Small",
            TextSize::Default => "Default",
            TextSize::Large => "Large",
            TextSize::Larger => "Larger",
        }
    }

    /// What every text size and line height is multiplied by.
    pub fn factor(self) -> f32 {
        match self {
            TextSize::Small => 0.9,
            TextSize::Default => 1.0,
            TextSize::Large => 1.12,
            TextSize::Larger => 1.25,
        }
    }
}

/// Where an interface font is used: headings and figures, or everything else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontRole {
    Display,
    Text,
}

impl FontRole {
    pub fn label(self) -> &'static str {
        match self {
            FontRole::Display => "Display",
            FontRole::Text => "Text",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UiFont {
    #[default]
    Inter,
    RedHatText,
    RedHatDisplay,
}

impl UiFont {
    pub const ALL: [UiFont; 3] = [UiFont::Inter, UiFont::RedHatText, UiFont::RedHatDisplay];

    pub fn label(self) -> &'static str {
        self.family()
    }

    pub fn family(self) -> &'static str {
        match self {
            UiFont::Inter => rune_theme_opencode::FAMILIES.0,
            UiFont::RedHatText => "Red Hat Text",
            UiFont::RedHatDisplay => "Red Hat Display",
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            UiFont::Inter => "Bundled with the app (OFL), so it looks the same everywhere.",
            UiFont::RedHatText | UiFont::RedHatDisplay => {
                "Read from this machine's font store; never bundled."
            }
        }
    }

    fn file_names(self) -> &'static [&'static str] {
        match self {
            UiFont::Inter => &[],
            UiFont::RedHatText => &["redhattext", "red-hat-text", "red_hat_text"],
            UiFont::RedHatDisplay => &["redhatdisplay", "red-hat-display", "red_hat_display"],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LogFont {
    /// The platform's monospaced UI font (SF Mono on macOS).
    System,
    /// IBM Plex Mono, bundled with the app.
    #[default]
    Plex,
    /// TX-02, read from the local font store when it is installed.
    Tx02,
}

impl LogFont {
    pub const ALL: [LogFont; 3] = [LogFont::System, LogFont::Plex, LogFont::Tx02];

    pub fn label(self) -> &'static str {
        match self {
            LogFont::System => "System mono",
            LogFont::Plex => "IBM Plex Mono",
            LogFont::Tx02 => "TX-02",
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            LogFont::System => "The platform's monospaced UI font, SF Mono on macOS.",
            LogFont::Plex => "Bundled with the app (OFL), so it looks the same everywhere.",
            LogFont::Tx02 => "Read from this machine's font store; never bundled.",
        }
    }

    pub fn family(self) -> Family {
        match self {
            LogFont::System => Family::SystemMono,
            LogFont::Plex => Family::Named("IBM Plex Mono"),
            LogFont::Tx02 => Family::Named("TX-02"),
        }
    }
}

#[derive(Clone)]
pub struct Settings {
    pub display_font: UiFont,
    pub text_font: UiFont,
    pub ui_fonts: Vec<UiFont>,
    pub log_font: LogFont,
    pub log_pager: bool,
    /// The TX-02 face found on this machine, when there is one.
    pub tx02: Option<PathBuf>,
    /// The run workspace as the user last arranged it; `None` lays each run out by its graph.
    pub layout: Option<Workspace>,
    columns: Option<toml::Value>,
    pub rails: Rails,
    pub theme: Theme,
    pub appearance: Appearance,
    pub text_size: TextSize,
    /// The sidebar's owner, origin and landed switches.
    pub filters: crate::filter::Filters,
    /// Display points per layout point: below 1 fits more on screen.
    pub zoom: f32,
    /// Draw charts through the CRT pass.
    pub crt: bool,
    /// Draw run graphs with less room in and between their nodes, unless a run is switched.
    pub compact_graph: bool,
    /// Keep profile keys in the system credential store, not in files.
    pub keychain: bool,
    /// Ask GitHub once a day whether a newer release exists.
    pub updates: bool,
    dismissed_controller_updates: BTreeMap<String, String>,
    /// Announce the signed-in user's runs as they finish.
    pub notify: bool,
    /// Announce decision requests the signed-in user may answer as they open.
    pub ask: bool,
    /// The editor pack files open in; `None` finds one.
    pub editor: Option<Editor>,
    /// Open files with `editor_command` instead of an editor app.
    pub editor_custom: bool,
    /// A shell command with `{file}` and `{line}`, for editors that are not apps.
    pub editor_command: String,
    /// Optional command for editing draft commit messages; empty uses `$VISUAL`/`$EDITOR` or the
    /// configured editor above with `--wait`.
    pub commit_editor_command: String,
    pub github_client_id: String,
    pub gitlab_apps: BTreeMap<String, String>,
    pub forge_links: BTreeMap<String, BTreeSet<String>>,
    /// Keys bound by hand, by command id; a command left out keeps its defaults.
    pub keys: BTreeMap<String, Vec<String>>,
    /// Check the shown pack file with crucible-lsp.
    pub checks: bool,
    /// Draw the views packs ship, which runs their plugins.
    pub view_plugins: bool,
    /// The profiles as written, each read on its own so one bad profile spoils only itself.
    profiles: BTreeMap<String, toml::Value>,
    /// The profile in use, by name.
    pub profile: Option<String>,
    /// The team each profile acts as (`team:<slug>`), by profile name.
    act_as: BTreeMap<String, String>,
    runs_range: BTreeMap<String, String>,
    pub kube_contexts: Vec<String>,
    favorites: BTreeMap<String, BTreeMap<String, BTreeSet<String>>>,
    /// Where draft working copies are kept; `None` keeps them in the app's data directory.
    pub drafts_dir: Option<PathBuf>,
    /// The cost and time ceilings a pack folder dropped on the app is test-fired under.
    pub drop_max_cost: f64,
    pub drop_max_time: String,
    /// The harness a drafting agent runs, and the sandbox it runs in.
    pub agent: crate::agent::Config,
    /// Why the file on disk did not read. While set, nothing is saved over it.
    pub unreadable: Option<String>,
    path: PathBuf,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Config {
    #[serde(skip_serializing_if = "Option::is_none")]
    display_font: Option<UiFont>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text_font: Option<UiFont>,
    #[serde(skip_serializing_if = "Option::is_none")]
    log_font: Option<LogFont>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plain_log: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tx02_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    layout: Option<toml::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace: Option<Workspace>,
    #[serde(skip_serializing_if = "Rails::is_fitted")]
    rails: Rails,
    #[serde(skip_serializing_if = "crate::filter::Filters::is_default")]
    filters: crate::filter::Filters,
    theme: Theme,
    appearance: Appearance,
    text_size: TextSize,
    zoom: Option<f32>,
    crt: Option<bool>,
    compact_graph: Option<bool>,
    keychain: Option<bool>,
    check_updates: Option<bool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    dismissed_controller_updates: BTreeMap<String, String>,
    notify: Option<bool>,
    notify_decisions: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    editor: Option<Editor>,
    editor_custom: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    editor_command: Option<String>,
    commit_editor_command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    github_client_id: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    gitlab_apps: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    forge_links: BTreeMap<String, BTreeSet<String>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    keys: BTreeMap<String, Vec<String>>,
    checks: Option<bool>,
    view_plugins: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    drafts_dir: Option<PathBuf>,
    drop_max_cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    drop_max_time: Option<String>,
    /// The team each profile acts as, by profile name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    act_as: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    runs_range: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    kube_contexts: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    favorites: BTreeMap<String, BTreeMap<String, BTreeSet<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<crate::agent::Config>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    profiles: BTreeMap<String, toml::Value>,
}

impl Settings {
    pub fn load() -> Self {
        Settings::load_from(config_path())
    }

    fn load_from(path: PathBuf) -> Self {
        let (mut config, unreadable) = match read(&path) {
            Ok(config) => (config, None),
            Err(why) => (Config::default(), Some(why)),
        };
        if unreadable.is_none()
            && config.profiles.is_empty()
            && let Some(dir) = path.parent().and_then(Path::parent)
            && let Ok(text) = fs::read_to_string(crate::profile::tauri::tauri_config(dir))
        {
            let crux_url = crux::config::ConnectArgs::from_env()
                .resolve()
                .map(|c| c.url)
                .unwrap_or_default();
            adopt_tauri(
                &mut config,
                crate::profile::tauri::from_tauri(&text, &crux_url),
            );
        }
        let tx02 = config
            .tx02_path
            .filter(|path| path.is_file())
            .or_else(find_tx02);
        let log_font = match config.log_font {
            Some(LogFont::Tx02) if tx02.is_none() => LogFont::Plex,
            Some(font) => font,
            None if tx02.is_some() => LogFont::Tx02,
            None => LogFont::Plex,
        };
        let ui_fonts: Vec<UiFont> = UiFont::ALL
            .into_iter()
            .filter(|font| font.file_names().is_empty() || installed(font.file_names()))
            .collect();
        let usable = |font: Option<UiFont>| {
            font.filter(|font| ui_fonts.contains(font))
                .unwrap_or_default()
        };
        let display_font = usable(config.display_font);
        let text_font = usable(config.text_font);
        Settings {
            display_font,
            text_font,
            ui_fonts,
            log_font,
            log_pager: !config.plain_log.unwrap_or(false),
            tx02,
            layout: config
                .workspace
                .or_else(|| {
                    let columns = config.layout.clone()?.try_into::<Columns>().ok()?;
                    Some(Workspace::from(columns))
                })
                .and_then(Workspace::repaired),
            columns: config.layout,
            rails: config.rails,
            filters: config.filters,
            theme: config.theme,
            appearance: config.appearance,
            text_size: config.text_size,
            zoom: config
                .zoom
                .filter(|z| ZOOMS.iter().any(|known| (known - z).abs() < 0.01))
                .unwrap_or(1.0),
            crt: config.crt.unwrap_or(false),
            compact_graph: config.compact_graph.unwrap_or(true),
            keychain: config.keychain.unwrap_or(false),
            updates: config.check_updates.unwrap_or(true),
            dismissed_controller_updates: config.dismissed_controller_updates,
            notify: config.notify.unwrap_or(true),
            ask: config.notify_decisions.unwrap_or(true),
            editor: config.editor,
            editor_custom: config.editor_custom.unwrap_or(false),
            editor_command: config.editor_command.unwrap_or_default(),
            commit_editor_command: config.commit_editor_command.unwrap_or_default(),
            github_client_id: config.github_client_id.unwrap_or_default(),
            gitlab_apps: config.gitlab_apps,
            forge_links: config.forge_links,
            keys: config.keys,
            checks: config.checks.unwrap_or(true),
            view_plugins: config.view_plugins.unwrap_or(false),
            profiles: config.profiles,
            profile: config.profile,
            act_as: config.act_as,
            runs_range: config.runs_range,
            kube_contexts: config.kube_contexts,
            favorites: config.favorites,
            drafts_dir: config.drafts_dir.filter(|dir| dir.is_absolute()),
            drop_max_cost: config
                .drop_max_cost
                .filter(|c| c.is_finite() && *c > 0.0)
                .unwrap_or(1.0),
            drop_max_time: config
                .drop_max_time
                .filter(|t| crate::form::minutes(t).is_some())
                .unwrap_or_else(|| "30m".to_string()),
            agent: config.agent.unwrap_or_default(),
            unreadable,
            path,
        }
    }

    /// Each configured profile, or why it cannot be read.
    pub fn profiles(&self) -> BTreeMap<String, Result<Profile, String>> {
        self.profiles
            .iter()
            .map(|(name, raw)| {
                let profile = raw
                    .clone()
                    .try_into::<Profile>()
                    .map_err(|e| format!("profile {name}: {}", e.message()))
                    .and_then(|p| p.check(name).map(|()| p));
                (name.clone(), profile)
            })
            .collect()
    }

    /// Add `profile` as `name`, or replace the one by that name.
    pub fn set_profile_def(&mut self, name: &str, profile: &Profile) -> Result<(), String> {
        profile.check(name)?;
        let raw = toml::Value::try_from(profile).map_err(|e| format!("{e}"))?;
        self.profiles.insert(name.to_string(), raw);
        self.save();
        Ok(())
    }

    pub fn remove_profile(&mut self, name: &str) {
        self.forge_links.remove(name);
        self.favorites.remove(name);
        self.dismissed_controller_updates.remove(name);
        if self.profiles.remove(name).is_some() {
            if self.profile.as_deref() == Some(name) {
                self.profile = None;
            }
            self.save();
        }
    }

    /// Where draft working copies are kept now.
    pub fn drafts_root(&self) -> Option<PathBuf> {
        crate::draft::root(self.drafts_dir.as_deref())
    }

    /// Keep draft working copies under `dir`, an absolute path or one under `~/`. An empty `dir`
    /// goes back to the app's data directory.
    pub fn set_drafts_dir(&mut self, dir: &str) -> Result<(), String> {
        let dir = dir.trim();
        let chosen = if dir.is_empty() {
            None
        } else if let Some(rest) = dir.strip_prefix("~/") {
            let home = std::env::var_os("HOME").ok_or("There is no home directory for ~")?;
            Some(PathBuf::from(home).join(rest))
        } else {
            Some(PathBuf::from(dir))
        };
        if chosen.as_deref().is_some_and(Path::is_relative) {
            return Err("The drafts folder is an absolute path".into());
        }
        self.drafts_dir = chosen;
        self.save();
        Ok(())
    }

    /// Set the drop ceilings, when both read.
    pub fn set_drop(&mut self, max_cost: &str, max_time: &str) -> Result<(), String> {
        let cost: f64 = max_cost
            .trim()
            .trim_start_matches('$')
            .parse()
            .ok()
            .filter(|c: &f64| c.is_finite() && *c > 0.0)
            .ok_or("The cost ceiling is a positive number of dollars")?;
        if crate::form::minutes(max_time.trim()).is_none() {
            return Err("The time ceiling looks like 30m or 2h".into());
        }
        self.drop_max_cost = cost;
        self.drop_max_time = max_time.trim().to_string();
        self.save();
        Ok(())
    }

    /// The team profile `name` acts as.
    pub fn act_as(&self, name: &str) -> Option<String> {
        self.act_as.get(name).cloned()
    }

    pub fn set_act_as(&mut self, name: &str, team: Option<String>) {
        let changed = match team {
            Some(team) => self.act_as.insert(name.to_string(), team.clone()) != Some(team),
            None => self.act_as.remove(name).is_some(),
        };
        if changed {
            self.save();
        }
    }

    pub fn favorites(&self, scope: crate::library::FavoriteScope<'_>) -> Option<&BTreeSet<String>> {
        self.favorites.get(scope.profile)?.get(scope.user)
    }

    pub fn toggle_favorite(&mut self, scope: crate::library::FavoriteScope<'_>, key: &str) {
        if self.unreadable.is_some() || scope.user.is_empty() {
            return;
        }
        let accounts = self.favorites.entry(scope.profile.to_string()).or_default();
        let saved = accounts.entry(scope.user.to_string()).or_default();
        if !saved.remove(key) {
            saved.insert(key.to_string());
        }
        if saved.is_empty() {
            accounts.remove(scope.user);
        }
        if accounts.is_empty() {
            self.favorites.remove(scope.profile);
        }
        self.save();
    }

    pub fn runs_range(&self, playbook: &str) -> Range {
        self.runs_range
            .get(playbook)
            .and_then(|saved| saved.parse().ok())
            .unwrap_or_default()
    }

    pub fn set_runs_range(&mut self, playbook: &str, range: Range) {
        let changed = match range {
            Range::All => self.runs_range.remove(playbook).is_some(),
            range => {
                let saved = range.to_string();
                self.runs_range.insert(playbook.to_string(), saved.clone()) != Some(saved)
            }
        };
        if changed {
            self.save();
        }
    }

    pub fn use_profile(&mut self, name: &str) {
        if self.profile.as_deref() != Some(name) {
            self.profile = Some(name.to_string());
            self.save();
        }
    }

    /// Where profiles keep their own keys.
    pub fn keys(&self) -> crate::keys::Store {
        self.keys_in(self.keychain)
    }

    /// The system credential store when `keychain`, else the key files.
    pub fn keys_in(&self, keychain: bool) -> crate::keys::Store {
        #[cfg(not(target_arch = "wasm32"))]
        if keychain {
            return crate::keys::Store::Keychain;
        }
        #[cfg(target_arch = "wasm32")]
        let _ = keychain;
        crate::keys::Store::Dir(self.keys_dir())
    }

    fn keys_dir(&self) -> PathBuf {
        self.path
            .parent()
            .map_or_else(|| PathBuf::from("profiles"), |dir| dir.join("profiles"))
    }

    pub fn config_path(&self) -> &Path {
        &self.path
    }

    pub fn font(&self, role: FontRole) -> UiFont {
        match role {
            FontRole::Display => self.display_font,
            FontRole::Text => self.text_font,
        }
    }

    pub fn set_font(&mut self, role: FontRole, font: UiFont) -> bool {
        if !self.ui_fonts.contains(&font) || self.font(role) == font {
            return false;
        }
        match role {
            FontRole::Display => self.display_font = font,
            FontRole::Text => self.text_font = font,
        }
        self.save();
        true
    }

    pub fn set_log_font(&mut self, font: LogFont) {
        if font == LogFont::Tx02 && self.tx02.is_none() {
            return;
        }
        self.log_font = font;
        self.save();
    }

    pub fn set_layout(&mut self, layout: Option<Workspace>) {
        if self.layout != layout {
            if layout.is_none() {
                self.columns = None;
            }
            self.layout = layout;
            self.save();
        }
    }

    pub fn set_rails(&mut self, rails: Rails) {
        if self.rails != rails {
            self.rails = rails;
            self.save();
        }
    }

    pub fn toggle_kube_context(&mut self, context: &str) {
        match self.kube_contexts.iter().position(|known| known == context) {
            Some(at) => {
                self.kube_contexts.remove(at);
            }
            None => self.kube_contexts.push(context.to_string()),
        }
        self.save();
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
        self.save();
    }

    pub fn set_crt(&mut self, on: bool) {
        self.crt = on;
        self.save();
    }

    pub fn set_compact_graph(&mut self, on: bool) {
        self.compact_graph = on;
        self.save();
    }

    pub fn set_keychain(&mut self, on: bool) {
        self.keychain = on;
        self.save();
    }

    pub fn set_checks(&mut self, on: bool) {
        self.checks = on;
        self.save();
    }

    pub fn set_view_plugins(&mut self, on: bool) {
        self.view_plugins = on;
        self.save();
    }

    pub fn set_filters(&mut self, filters: crate::filter::Filters) {
        self.filters = filters;
        self.save();
    }

    pub fn set_updates(&mut self, on: bool) {
        self.updates = on;
        self.save();
    }

    pub fn controller_update_dismissed(&self, profile: &str, version: &str) -> bool {
        self.dismissed_controller_updates
            .get(profile)
            .is_some_and(|dismissed| {
                crate::version::beside(dismissed, version) == Some(std::cmp::Ordering::Equal)
            })
    }

    pub fn dismiss_controller_update(&mut self, profile: &str, version: &str) {
        self.dismissed_controller_updates
            .insert(profile.to_string(), version.to_string());
        self.save();
    }

    pub fn set_notify(&mut self, on: bool) {
        self.notify = on;
        self.save();
    }

    pub fn set_ask(&mut self, on: bool) {
        self.ask = on;
        self.save();
    }

    pub fn set_editor_command(&mut self, custom: bool, command: &str) {
        self.editor_custom = custom;
        self.editor_command = command.to_string();
        self.save();
    }

    pub fn set_commit_editor_command(&mut self, command: &str) {
        self.commit_editor_command = command.to_string();
        self.save();
    }

    pub fn set_github_client_id(&mut self, id: &str) {
        self.github_client_id = id.trim().to_string();
        self.save();
    }

    pub fn set_gitlab_app(&mut self, host: &str, client_id: &str) {
        self.gitlab_apps
            .insert(host.to_string(), client_id.trim().to_string());
        self.save();
    }

    pub fn remove_gitlab_app(&mut self, host: &str) {
        self.gitlab_apps.remove(host);
        self.save();
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn forge_accounts(&self) -> Vec<crate::forge::Account> {
        std::iter::once(crate::forge::Account::Github)
            .chain(
                self.gitlab_apps
                    .keys()
                    .map(|host| crate::forge::Account::Gitlab(host.clone())),
            )
            .collect()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn forge_linked(&self, profile: &str, account: &crate::forge::Account) -> bool {
        self.forge_links
            .get(profile)
            .is_some_and(|accounts| accounts.contains(&account.store_key()))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn forge_profiles(&self, account: &crate::forge::Account) -> Vec<String> {
        let key = account.store_key();
        self.forge_links
            .iter()
            .filter(|(_, accounts)| accounts.contains(&key))
            .map(|(profile, _)| profile.clone())
            .collect()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_forge_linked(&mut self, profile: &str, account: &crate::forge::Account, on: bool) {
        let key = account.store_key();
        match on {
            true => {
                self.forge_links
                    .entry(profile.to_string())
                    .or_default()
                    .insert(key);
            }
            false => {
                if let Some(accounts) = self.forge_links.get_mut(profile) {
                    accounts.remove(&key);
                    if accounts.is_empty() {
                        self.forge_links.remove(profile);
                    }
                }
            }
        }
        self.save();
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn client_id(&self, account: &crate::forge::Account) -> String {
        match account {
            crate::forge::Account::Github => self.github_client_id.clone(),
            crate::forge::Account::Gitlab(host) => {
                self.gitlab_apps.get(host).cloned().unwrap_or_default()
            }
        }
    }

    pub fn set_editor(&mut self, editor: Option<Editor>) {
        self.editor_custom = false;
        self.editor = editor;
        self.save();
    }

    /// Bind `command` to `keys`, or back to its defaults with `None`.
    pub fn set_keys(&mut self, command: &str, keys: Option<Vec<String>>) {
        match keys {
            Some(keys) => self.keys.insert(command.to_string(), keys),
            None => self.keys.remove(command),
        };
        self.save();
    }

    pub fn set_zoom(&mut self, zoom: f32) {
        self.zoom = zoom;
        self.save();
    }

    pub fn set_text_size(&mut self, size: TextSize) {
        self.text_size = size;
        self.save();
    }

    pub fn set_appearance(&mut self, appearance: Appearance) {
        self.appearance = appearance;
        self.save();
    }

    pub fn set_log_pager(&mut self, on: bool) {
        self.log_pager = on;
        self.save();
    }

    fn save(&self) {
        if self.unreadable.is_some() {
            return;
        }
        let config = Config {
            display_font: (self.display_font != UiFont::Inter).then_some(self.display_font),
            text_font: (self.text_font != UiFont::Inter).then_some(self.text_font),
            log_font: Some(self.log_font),
            plain_log: (!self.log_pager).then_some(true),
            tx02_path: None,
            layout: self.columns.clone(),
            workspace: self.layout.clone(),
            rails: self.rails,
            filters: self.filters,
            theme: self.theme,
            appearance: self.appearance,
            text_size: self.text_size,
            zoom: Some(self.zoom),
            crt: Some(self.crt),
            compact_graph: Some(self.compact_graph),
            keychain: Some(self.keychain),
            check_updates: Some(self.updates),
            dismissed_controller_updates: self.dismissed_controller_updates.clone(),
            notify: Some(self.notify),
            notify_decisions: Some(self.ask),
            editor: self.editor,
            editor_custom: Some(self.editor_custom),
            editor_command: (!self.editor_command.is_empty()).then(|| self.editor_command.clone()),
            commit_editor_command: (!self.commit_editor_command.is_empty())
                .then(|| self.commit_editor_command.clone()),
            github_client_id: (!self.github_client_id.is_empty())
                .then(|| self.github_client_id.clone()),
            gitlab_apps: self.gitlab_apps.clone(),
            forge_links: self.forge_links.clone(),
            keys: self.keys.clone(),
            checks: Some(self.checks),
            view_plugins: Some(self.view_plugins),
            profile: self.profile.clone(),
            act_as: self.act_as.clone(),
            runs_range: self.runs_range.clone(),
            kube_contexts: self.kube_contexts.clone(),
            favorites: self.favorites.clone(),
            profiles: self.profiles.clone(),
            drafts_dir: self.drafts_dir.clone(),
            drop_max_cost: Some(self.drop_max_cost),
            drop_max_time: Some(self.drop_max_time.clone()),
            agent: (self.agent != crate::agent::Config::default()).then(|| self.agent.clone()),
        };
        let Ok(text) = toml::to_string(&config) else {
            return;
        };
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let file = fs::canonicalize(&self.path).unwrap_or_else(|_| self.path.clone());
        let partial = file.with_extension("toml.partial");
        if fs::write(&partial, text).is_ok() && fs::rename(&partial, &file).is_err() {
            let _ = fs::remove_file(&partial);
        }
    }
}

/// The config at `path`, the default when there is no file, or why the file does not read.
fn read(path: &Path) -> Result<Config, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(e.to_string()),
    };
    toml::from_str(&text).map_err(|e| {
        let line = e
            .span()
            .map_or(1, |span| text[..span.start].matches('\n').count() + 1);
        format!("line {line}: {}", e.message())
    })
}

/// The fonts registered with Rune: the theme's faces, plus TX-02 read from this machine when
/// present, and never shipped.
pub fn fonts(settings: &Settings) -> &'static [&'static [u8]] {
    let mut fonts: Vec<&'static [u8]> = rune_theme_opencode::FONTS.to_vec();
    if let Some(path) = &settings.tx02
        && let Ok(bytes) = fs::read(path)
    {
        fonts.push(Box::leak(bytes.into_boxed_slice()));
    }
    Box::leak(fonts.into_boxed_slice())
}

pub fn families(settings: &Settings) -> (&'static str, &'static str) {
    (settings.text_font.family(), rune_theme_opencode::FAMILIES.1)
}

/// Take the retired Tauri app's profiles, the one it opened by default and its drop ceilings,
/// where `config` sets none of its own.
fn adopt_tauri(config: &mut Config, old: crate::profile::tauri::Tauri) {
    config.profiles = old
        .profiles
        .iter()
        .filter_map(|(name, profile)| Some((name.clone(), toml::Value::try_from(profile).ok()?)))
        .collect();
    if config.profile.is_none() {
        config.profile = old.default;
    }
    if let (None, None, Some((cost, time))) =
        (config.drop_max_cost, &config.drop_max_time, old.drop)
    {
        config.drop_max_cost = Some(cost);
        config.drop_max_time = Some(time);
    }
}

fn config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("crucible-playbooks").join("config.toml")
}

fn find_tx02() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("TX02_FONT") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    font_dirs()
        .iter()
        .find_map(|dir| scan(dir, 0, &["tx-02", "tx02"]))
}

fn installed(names: &[&str]) -> bool {
    font_dirs().iter().any(|dir| scan(dir, 0, names).is_some())
}

fn font_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut dirs = Vec::new();
    if let Some(home) = home {
        dirs.push(home.join("Library/Fonts"));
        dirs.push(home.join(".local/share/fonts"));
        dirs.push(home.join(".fonts"));
    }
    for dir in [
        "/Library/Fonts",
        "/System/Library/Fonts",
        "/usr/local/share/fonts",
        "/usr/share/fonts",
    ] {
        dirs.push(PathBuf::from(dir));
    }
    dirs
}

/// Depth-bounded so a font tree with a symlink loop cannot hang the app at startup.
fn scan(dir: &Path, depth: usize, names: &[&str]) -> Option<PathBuf> {
    if depth > 3 {
        return None;
    }
    let entries = fs::read_dir(dir).ok()?;
    let mut fallback = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = scan(&path, depth + 1, names) {
                return Some(found);
            }
            continue;
        }
        let name = path.file_name()?.to_string_lossy().to_lowercase();
        let extension = path.extension()?.to_string_lossy().to_lowercase();
        if extension != "ttf" && extension != "otf" {
            continue;
        }
        if !names.iter().any(|wanted| name.contains(wanted)) {
            continue;
        }
        if ["italic", "oblique", "bold", "semicondensed"]
            .iter()
            .any(|skip| name.contains(skip))
        {
            continue;
        }
        if name.contains("regular") {
            return Some(path);
        }
        fallback.get_or_insert(path);
    }
    fallback
}

#[cfg(test)]
mod tests {
    #[test]
    fn zoom_steps_walk_the_known_zooms_and_stop_at_the_ends() {
        use crate::settings::{ZOOMS, zoom_step};
        assert_eq!(zoom_step(1.0, -1), 0.9);
        assert_eq!(zoom_step(1.0, 1), 1.1);
        assert_eq!(zoom_step(ZOOMS[0], -1), ZOOMS[0]);
        assert_eq!(zoom_step(1.5, 1), 1.5);
        assert_eq!(
            zoom_step(0.95, -1),
            0.9,
            "between stops goes to the one below"
        );
        assert_eq!(zoom_step(0.95, 1), 1.0);
    }

    use crate::settings::*;

    #[test]
    fn a_column_layout_is_read_once_and_kept_for_older_versions_until_a_reset() {
        use crate::workspace::PaneKind;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crucible-playbooks").join("config.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let columns = r#"
[[layout.columns]]
share = 1.0

[[layout.columns.groups]]
tabs = ["log", "tasks"]
active = "tasks"
share = 1.0
"#;
        fs::write(&path, columns).unwrap();
        let mut settings = Settings::load_from(path.clone());
        let mut layout = settings.layout.clone().unwrap();
        assert!(layout.showing(PaneKind::Tasks));
        assert_eq!(layout.groups().count(), 1);

        layout.activate(PaneKind::Graph);
        settings.set_layout(Some(layout.clone()));
        let text = fs::read_to_string(&path).unwrap();
        let stored: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(
            stored["layout"],
            toml::from_str::<toml::Value>(columns).unwrap()["layout"],
            "older versions still read the columns they wrote"
        );
        assert!(stored.get("workspace").is_some());
        assert_eq!(Settings::load_from(path.clone()).layout, Some(layout));

        settings.set_layout(None);
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("layout") && !text.contains("workspace"));
        assert_eq!(Settings::load_from(path.clone()).layout, None);
    }

    #[test]
    fn the_update_check_is_on_until_turned_off_and_stays_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crucible-playbooks").join("config.toml");
        let mut settings = Settings::load_from(path.clone());
        assert!(settings.updates);
        settings.set_updates(false);
        assert!(!Settings::load_from(path.clone()).updates);
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("check_updates = false")
        );
    }

    #[test]
    fn dismissing_an_update_survives_restarts_but_not_a_new_version_or_profile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut settings = Settings::load_from(path.clone());
        assert!(!settings.controller_update_dismissed("production", "0.9.8"));
        settings.dismiss_controller_update("production", "0.9.8");
        let read = Settings::load_from(path);
        assert!(read.controller_update_dismissed("production", "0.9.8"));
        assert!(read.controller_update_dismissed("production", "v0.9.8+rebuilt"));
        assert!(!read.controller_update_dismissed("production", "0.9.9"));
        assert!(!read.controller_update_dismissed("staging", "0.9.8"));
        assert!(!read.controller_update_dismissed("production", "unknown"));
    }

    #[test]
    fn the_log_pager_is_on_until_turned_off_and_stays_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crucible-playbooks").join("config.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "log_pager = false\n").unwrap();
        let mut settings = Settings::load_from(path.clone());
        assert!(settings.log_pager);
        settings.set_theme(Theme::Moss);
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("log_pager") && !text.contains("plain_log"));
        assert!(Settings::load_from(path.clone()).log_pager);
        settings.set_log_pager(false);
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("plain_log = true")
        );
        assert!(!Settings::load_from(path.clone()).log_pager);
        settings.set_log_pager(true);
        assert!(Settings::load_from(path.clone()).log_pager);
    }

    #[test]
    fn pack_views_are_off_until_turned_on_and_stay_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crucible-playbooks").join("config.toml");
        let mut settings = Settings::load_from(path.clone());
        assert!(!settings.view_plugins);
        settings.set_theme(Theme::Moss);
        assert!(!Settings::load_from(path.clone()).view_plugins);
        settings.set_view_plugins(true);
        assert!(Settings::load_from(path.clone()).view_plugins);
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("view_plugins = true")
        );
    }

    #[test]
    fn graphs_draw_compact_until_turned_roomy_and_stay_roomy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crucible-playbooks").join("config.toml");
        let mut settings = Settings::load_from(path.clone());
        assert!(settings.compact_graph);
        settings.set_compact_graph(false);
        assert!(!Settings::load_from(path.clone()).compact_graph);
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("compact_graph = false")
        );
    }

    #[test]
    fn with_no_profiles_of_its_own_the_app_takes_the_tauri_apps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crucible-playbooks").join("config.toml");
        let tauri = crate::profile::tauri::tauri_config(dir.path());
        fs::create_dir_all(tauri.parent().unwrap()).unwrap();
        fs::write(
            &tauri,
            "default_profile = \"local\"\n[profiles.local]\nurl = \"http://127.0.0.1:8870\"\n[drop]\nmax_cost = 3.0\nmax_time = \"1h\"\n",
        )
        .unwrap();
        let settings = Settings::load_from(path.clone());
        assert!(settings.profiles()["local"].is_ok());
        assert_eq!(settings.profile.as_deref(), Some("local"));
        assert_eq!(
            (settings.drop_max_cost, settings.drop_max_time.as_str()),
            (3.0, "1h")
        );

        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "[profiles.own]\nurl = \"https://own.example.com\"\n").unwrap();
        let own = Settings::load_from(path);
        assert_eq!(
            own.profiles().keys().collect::<Vec<_>>(),
            ["own"],
            "its own profiles win"
        );
        assert_eq!(own.drop_max_cost, 1.0);
    }

    #[test]
    fn a_bad_profile_spoils_only_itself_and_survives_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
theme = "moss"
profile = "good"

[profiles.good]
url = "https://api.example.com"

[profiles.typo]
url = "https://api.example.com"
proxxy = "socks5://127.0.0.1:1080"
"#,
        )
        .unwrap();
        let mut settings = Settings::load_from(path.clone());
        assert_eq!(
            settings.theme,
            Theme::Moss,
            "the rest of the file still reads"
        );
        let profiles = settings.profiles();
        assert!(profiles["good"].is_ok());
        assert!(profiles["typo"].as_ref().unwrap_err().contains("proxxy"));

        settings.set_theme(Theme::Ember);
        let again = Settings::load_from(path.clone());
        assert!(
            fs::read_to_string(&path).unwrap().contains("proxxy"),
            "the bad profile is kept as written for its owner to fix"
        );
        assert_eq!(again.profile.as_deref(), Some("good"));

        let jump = Profile {
            url: "https://internal.example.com".into(),
            proxy: Some("socks5h://127.0.0.1:1080".into()),
            tunnel: Some("ssh -N -D 1080 jumpbox".into()),
            shell: Some("/bin/bash".into()),
            ..Profile::default()
        };
        settings.set_profile_def("jump", &jump).unwrap();
        assert_eq!(
            Settings::load_from(path.clone()).profiles()["jump"],
            Ok(jump)
        );
        assert!(
            settings
                .set_profile_def("bad name", &Profile::default())
                .is_err()
        );
        settings.use_profile("jump");
        settings.remove_profile("jump");
        let after = Settings::load_from(path);
        assert_eq!(
            after.profile, None,
            "removing the profile in use forgets it"
        );
        assert!(!after.profiles().contains_key("jump"));
    }

    #[test]
    fn watched_clusters_survive_switching_and_removing_controller_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut settings = Settings::load_from(path.clone());
        settings
            .set_profile_def(
                "wdc",
                &Profile {
                    url: "https://wdc.example.com".to_string(),
                    ..Profile::default()
                },
            )
            .unwrap();
        settings.toggle_kube_context("pirate");
        settings.toggle_kube_context("wdc");
        settings.use_profile("wdc");
        settings.use_profile("default");
        settings.remove_profile("wdc");
        assert_eq!(Settings::load_from(path).kube_contexts, ["pirate", "wdc"]);
    }

    #[test]
    fn favorites_survive_restarts_and_stay_with_their_profile_account_and_kind() {
        use crate::library::FavoriteScope;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut settings = Settings::load_from(path.clone());
        let scope = || FavoriteScope {
            profile: "production",
            user: "wren",
        };
        settings.toggle_favorite(scope(), "registered:triage");
        settings.toggle_favorite(scope(), "draft:triage");
        settings.toggle_favorite(
            FavoriteScope {
                profile: "local",
                user: "wren",
            },
            "draft:local",
        );
        settings.toggle_favorite(
            FavoriteScope {
                profile: "production",
                user: "robin",
            },
            "draft:other",
        );
        let read = Settings::load_from(path.clone());
        let saved = read.favorites(scope()).unwrap();
        assert_eq!(
            saved.iter().map(String::as_str).collect::<Vec<_>>(),
            ["draft:triage", "registered:triage"]
        );
        assert!(
            read.favorites(FavoriteScope {
                profile: "production",
                user: "robin"
            })
            .unwrap()
            .contains("draft:other")
        );
        assert!(
            read.favorites(FavoriteScope {
                profile: "local",
                user: "wren"
            })
            .unwrap()
            .contains("draft:local")
        );
        assert!(
            read.favorites(FavoriteScope {
                profile: "local",
                user: "robin"
            })
            .is_none()
        );
        settings.toggle_favorite(scope(), "registered:triage");
        let read = Settings::load_from(path.clone());
        assert_eq!(
            read.favorites(scope())
                .unwrap()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["draft:triage"]
        );
        settings.toggle_favorite(scope(), "draft:triage");
        let read = Settings::load_from(path);
        assert!(read.favorites(scope()).is_none());
        assert!(
            read.favorites(FavoriteScope {
                profile: "production",
                user: "robin"
            })
            .is_some()
        );
    }

    #[test]
    fn the_timeline_range_is_kept_per_playbook_until_it_is_all_again() {
        use crate::runs::Range;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crucible-playbooks").join("config.toml");
        let mut settings = Settings::load_from(path.clone());
        assert_eq!(settings.runs_range("triage"), Range::All);

        settings.set_runs_range("triage", Range::Last(7));
        settings.set_runs_range(
            "backport",
            Range::Days {
                from: 20_780,
                to: 20_783,
            },
        );
        let read = Settings::load_from(path.clone());
        assert_eq!(read.runs_range("triage"), Range::Last(7));
        assert_eq!(
            read.runs_range("backport"),
            Range::Days {
                from: 20_780,
                to: 20_783
            }
        );
        assert_eq!(read.runs_range("other"), Range::All);

        settings.set_runs_range("triage", Range::All);
        assert_eq!(
            Settings::load_from(path.clone()).runs_range("triage"),
            Range::All
        );
        settings.set_runs_range("backport", Range::All);
        assert!(!fs::read_to_string(&path).unwrap().contains("runs_range"));

        fs::write(&path, "[runs_range]\ntriage = \"soon\"\n").unwrap();
        assert_eq!(Settings::load_from(path).runs_range("triage"), Range::All);
    }

    #[test]
    fn the_team_a_profile_acts_as_is_kept_per_profile_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crucible-playbooks").join("config.toml");
        let mut settings = Settings::load_from(path.clone());
        assert_eq!(settings.act_as("mpp"), None);

        settings.set_act_as("mpp", Some("team:infra".into()));
        settings.set_act_as("local", Some("team:lab".into()));
        let read = Settings::load_from(path.clone());
        assert_eq!(read.act_as("mpp").as_deref(), Some("team:infra"));
        assert_eq!(read.act_as("local").as_deref(), Some("team:lab"));

        settings.set_act_as("mpp", None);
        let read = Settings::load_from(path.clone());
        assert_eq!(read.act_as("mpp"), None);
        assert_eq!(read.act_as("local").as_deref(), Some("team:lab"));
        settings.set_act_as("local", None);
        assert!(!fs::read_to_string(&path).unwrap().contains("act_as"));
    }

    #[test]
    fn a_file_that_does_not_read_is_reported_and_never_saved_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crucible-playbooks").join("config.toml");
        let tauri = crate::profile::tauri::tauri_config(dir.path());
        fs::create_dir_all(tauri.parent().unwrap()).unwrap();
        fs::write(&tauri, "[profiles.old]\nurl = \"http://127.0.0.1:8870\"\n").unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let written = "profile = \"mine\"\ntheme = \"mauve\"\n\n[profiles.mine]\nurl = \"https://mine.example.com\"\n";
        fs::write(&path, written).unwrap();

        let mut settings = Settings::load_from(path.clone());
        let why = settings.unreadable.clone().expect("the file does not read");
        assert!(why.starts_with("line 2: "), "{why}");
        assert!(why.contains("mauve"), "{why}");
        assert!(
            settings.profiles().is_empty(),
            "the Tauri app's profiles do not stand in for a file that is there"
        );

        settings.set_theme(Theme::Ember);
        settings.set_zoom(1.25);
        settings.use_profile("other");
        settings
            .set_profile_def(
                "new",
                &Profile {
                    url: "https://new.example.com".into(),
                    ..Profile::default()
                },
            )
            .unwrap();
        settings.remove_profile("new");
        settings.set_drop("2", "1h").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), written);
        assert_eq!(
            fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1,
            "nothing is left beside it"
        );

        fs::write(&path, written.replace("mauve", "moss")).unwrap();
        let mut fixed = Settings::load_from(path.clone());
        assert_eq!(fixed.unreadable, None);
        assert_eq!(fixed.theme, Theme::Moss);
        fixed.set_theme(Theme::Ember);
        let again = Settings::load_from(path);
        assert_eq!(again.theme, Theme::Ember);
        assert!(again.profiles()["mine"].is_ok());
    }

    #[test]
    fn the_sidebar_switches_are_kept_once_they_leave_their_defaults() {
        use crate::filter::{Filters, LandedFilter, OriginFilter, OwnerFilter};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crucible-playbooks").join("config.toml");
        let mut settings = Settings::load_from(path.clone());
        assert_eq!(settings.filters, Filters::default());
        settings.set_theme(Theme::Moss);
        assert!(!fs::read_to_string(&path).unwrap().contains("filters"));

        let picked = Filters {
            owner: OwnerFilter::All,
            origin: OriginFilter::Drafts,
            landed: LandedFilter::Week,
        };
        settings.set_filters(picked);
        assert_eq!(Settings::load_from(path.clone()).filters, picked);

        fs::write(&path, "[filters]\norigin = \"schedules\"\n").unwrap();
        assert_eq!(
            Settings::load_from(path.clone()).filters,
            Filters {
                origin: OriginFilter::Schedules,
                ..Filters::default()
            },
            "a switch the file leaves out keeps its default"
        );

        settings.set_filters(Filters::default());
        assert!(!fs::read_to_string(&path).unwrap().contains("filters"));
    }

    #[test]
    fn no_file_is_not_an_unreadable_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crucible-playbooks").join("config.toml");
        let mut settings = Settings::load_from(path.clone());
        assert_eq!(settings.unreadable, None);
        settings.set_theme(Theme::Midnight);
        assert_eq!(Settings::load_from(path).theme, Theme::Midnight);
    }

    #[test]
    fn a_save_replaces_the_file_whole_and_writes_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles").join("playbooks.toml");
        fs::create_dir_all(real.parent().unwrap()).unwrap();
        fs::write(&real, "theme = \"moss\"\n").unwrap();
        let path = dir.path().join("config").join("config.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();

        let mut settings = Settings::load_from(path.clone());
        assert_eq!(settings.theme, Theme::Moss);
        settings.set_theme(Theme::Ember);
        assert!(
            fs::symlink_metadata(&path).unwrap().is_symlink(),
            "the link stays a link"
        );
        assert!(fs::read_to_string(&real).unwrap().contains("ember"));
        for folder in [real.parent().unwrap(), path.parent().unwrap()] {
            assert_eq!(
                fs::read_dir(folder).unwrap().count(),
                1,
                "no partial file is left in {}",
                folder.display()
            );
        }
    }

    #[test]
    fn display_and_text_fonts_are_kept_apart_while_this_machine_can_draw_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crucible-playbooks").join("config.toml");
        let mut settings = Settings::load_from(path.clone());
        assert_eq!(settings.font(FontRole::Display), UiFont::Inter);
        assert_eq!(settings.font(FontRole::Text), UiFont::Inter);
        assert!(settings.ui_fonts.contains(&UiFont::Inter));

        settings.ui_fonts = vec![UiFont::Inter];
        assert!(
            !settings.set_font(FontRole::Text, UiFont::RedHatText),
            "a missing font is refused"
        );
        assert_eq!(settings.font(FontRole::Text), UiFont::Inter);
        assert!(
            !fs::read_to_string(&path)
                .unwrap_or_default()
                .contains("_font = \"red")
        );

        settings.ui_fonts = UiFont::ALL.to_vec();
        assert!(settings.set_font(FontRole::Display, UiFont::RedHatDisplay));
        assert!(settings.set_font(FontRole::Text, UiFont::RedHatText));
        assert!(
            !settings.set_font(FontRole::Text, UiFont::RedHatText),
            "picking it again is a no-op"
        );
        assert_eq!(settings.font(FontRole::Display), UiFont::RedHatDisplay);
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("display_font = \"red-hat-display\""),
            "{text}"
        );
        assert!(text.contains("text_font = \"red-hat-text\""), "{text}");
        assert_eq!(
            families(&settings).0,
            "Red Hat Text",
            "the sans slot is the text font"
        );

        let reloaded = Settings::load_from(path.clone());
        for (role, picked) in [
            (FontRole::Display, UiFont::RedHatDisplay),
            (FontRole::Text, UiFont::RedHatText),
        ] {
            let expected = if reloaded.ui_fonts.contains(&picked) {
                picked
            } else {
                UiFont::Inter
            };
            assert_eq!(
                reloaded.font(role),
                expected,
                "an uninstalled font falls back to Inter"
            );
        }

        assert!(settings.set_font(FontRole::Display, UiFont::Inter));
        assert!(settings.set_font(FontRole::Text, UiFont::Inter));
        assert!(!fs::read_to_string(&path).unwrap().contains("_font = \"red"));
    }

    #[test]
    fn the_font_scan_finds_red_hat_faces_by_file_name() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("redhat")).unwrap();
        fs::write(dir.path().join("redhat/RedHatText-Regular.otf"), b"").unwrap();
        assert!(scan(dir.path(), 0, UiFont::RedHatText.file_names()).is_some());
        assert!(scan(dir.path(), 0, UiFont::RedHatDisplay.file_names()).is_none());
    }

    #[test]
    fn the_tx02_scan_ignores_italic_and_condensed_faces() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "TX-02-SemiCondensed.otf",
            "TX-02-Italic.otf",
            "TX-02-Regular.otf",
        ] {
            fs::write(dir.path().join(name), b"").unwrap();
        }
        assert_eq!(
            scan(dir.path(), 0, &["tx-02", "tx02"])
                .unwrap()
                .file_name()
                .unwrap(),
            "TX-02-Regular.otf"
        );
    }

    #[test]
    fn the_drafts_folder_is_kept_when_absolute_and_dropped_when_emptied() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crucible-playbooks").join("config.toml");
        let mut settings = Settings::load_from(path.clone());
        assert_eq!(settings.drafts_dir, None);

        assert_eq!(
            settings.set_drafts_dir("packs/drafts"),
            Err("The drafts folder is an absolute path".to_string())
        );
        assert!(settings.set_drafts_dir("~").is_err());
        assert_eq!(settings.drafts_dir, None);
        assert!(!path.exists(), "a refused folder saves nothing");

        settings.set_drafts_dir(" /work/drafts ").unwrap();
        assert_eq!(settings.drafts_dir, Some(PathBuf::from("/work/drafts")));
        assert_eq!(
            Settings::load_from(path.clone()).drafts_dir,
            Some(PathBuf::from("/work/drafts"))
        );
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("drafts_dir = \"/work/drafts\"")
        );

        settings.set_drafts_dir("~/packs").unwrap();
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert_eq!(
            Settings::load_from(path.clone()).drafts_dir,
            Some(home.join("packs"))
        );

        settings.set_drafts_dir("").unwrap();
        assert_eq!(Settings::load_from(path.clone()).drafts_dir, None);
        assert!(!fs::read_to_string(&path).unwrap().contains("drafts_dir"));
    }

    #[test]
    fn a_relative_drafts_folder_in_the_file_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crucible-playbooks").join("config.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "drafts_dir = \"drafts\"\n").unwrap();
        let settings = Settings::load_from(path);
        assert_eq!(settings.unreadable, None);
        assert_eq!(settings.drafts_dir, None);
    }
}

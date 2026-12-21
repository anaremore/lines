//! Provider extension point (decision 0020).
//!
//! Sources that are not built in (connectors kept outside this repository) register a
//! [`SourceExtension`]: its CLI name and help, a [`Provider`] (id, capabilities, symbol
//! rules, I/O-free sessions per decision 0011), availability rules and a connector that opens
//! the connection's [`DynTransport`]. The feed then drives it exactly like a built-in source:
//! same connection loop, reconnect backoff, recording, local store and indicators.
//!
//! Registered extensions are process-wide ([`register`]) so a recording made with one can be
//! replayed by the same build: [`crate::Source::Replay`] looks the recording's provider up
//! here when it isn't a built-in one.
//!
//! Nothing here names a vendor. The public `lines` app registers one built-in source this way
//! (Databento, decision 0033, from the `lines-databento` crate); official builds add theirs.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Result, bail};
pub use futures_util::future::BoxFuture;
use lines_core::{ContractKey, Product, ProductId};
use parking_lot::RwLock;

use crate::provider::{Frame, Provider};
use crate::transport::Transport;

/// The extension interface's version (decision 0030 §10). A connector says which version it
/// was built against ([`SourceExtension::api_version`]); any other is refused when it
/// registers, with a message, never loaded wrong. Bumped when the interface's meaning changes.
pub const API_VERSION: u32 = 2;

/// A setting a source describes for Settings › Connections (decision 0030 §3): the public
/// app draws it and stores its value, so it never has to know the connector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    /// Stable key, unique within the source (`api-key`): the stored value's name.
    pub key: &'static str,
    /// What the row says ("API key").
    pub label: &'static str,
    pub kind: FieldKind,
    /// Without a value the source shows "not set up" and isn't started.
    pub required: bool,
    /// An environment variable that overrides the stored value (tests, headless runs).
    pub env: Option<&'static str>,
    /// For a secret: the OS keychain entry the connector already reads itself (its target on
    /// Windows, its service on macOS and Linux), with the source's name as its account, so a
    /// key saved in Settings replaces the item the connector's documentation has users make.
    /// `None`: Lines' own entry (service `lines`, account `<source>.<key>`).
    pub keychain: Option<&'static str>,
}

/// How a [`Field`] is entered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldKind {
    Text,
    /// One of these values (the first is the default), side by side.
    Choice(&'static [&'static str]),
    /// One of these values from a list (a server, a region), some perhaps not offered yet: an
    /// option with a reason shows dimmed with it and can't be chosen. The first available one
    /// is the default, and a saved value that isn't available reads as that default. The
    /// field's environment variable still overrides whatever is chosen (tests, headless runs).
    Options(&'static [Choice]),
    /// `"on"` or `"off"` (absent: off).
    Switch,
    /// Kept in the OS keychain, never displayed, only masked (decisions 0030 §4 and 0035); never in the settings file,
    /// workspaces, logs or diagnostics.
    Secret,
}

/// One value of a [`FieldKind::Options`] list.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    /// The stored value, also what the list shows.
    pub value: &'static str,
    /// `Some(reason)`: listed but not offered ("after setup"): dimmed with the reason, never
    /// chosen or stored.
    pub unavailable: Option<&'static str>,
}

impl Choice {
    /// An option that can be chosen.
    pub const fn new(value: &'static str) -> Choice {
        Choice {
            value,
            unavailable: None,
        }
    }

    /// An option listed with the reason it can't be chosen yet.
    pub const fn unavailable(value: &'static str, reason: &'static str) -> Choice {
        Choice {
            value,
            unavailable: Some(reason),
        }
    }
}

impl FieldKind {
    /// Whether `value` may be stored for a field of this kind: a choice's or an option's value
    /// (an unavailable option never), `on`/`off` for a switch, anything for text.
    pub fn allows(&self, value: &str) -> bool {
        match self {
            FieldKind::Text | FieldKind::Secret => true,
            FieldKind::Choice(c) => c.contains(&value),
            FieldKind::Options(o) => o
                .iter()
                .any(|c| c.value == value && c.unavailable.is_none()),
            FieldKind::Switch => matches!(value, "on" | "off"),
        }
    }

    /// The value in force with nothing (allowed) saved: a choice's first, an option list's
    /// first available.
    pub fn default_value(&self) -> Option<&'static str> {
        match self {
            FieldKind::Choice(c) => c.first().copied(),
            FieldKind::Options(o) => o.iter().find(|c| c.unavailable.is_none()).map(|c| c.value),
            _ => None,
        }
    }
}

/// A button a source adds to its card in Settings › Connections (Connect, Disconnect, fetching
/// a server list): the public app draws it and does the generic part of its [`ActionKind`],
/// and the connector does its own part in [`SourceExtension::run_action`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct SourceAction {
    /// Stable key, unique within the source (`connect`): what `run_action` is given.
    pub key: &'static str,
    /// What the button says ("Refresh systems").
    pub label: &'static str,
    pub kind: ActionKind,
}

/// What the app does around a [`SourceAction`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ActionKind {
    /// Start the source again: the connector's action first (clearing whatever stops it
    /// logging in on its own, such as a refused login's block), then the app forgets this
    /// run's refusal or disconnect and makes one connection attempt, as Test does.
    Connect,
    /// Stop the source for this run: panes on it move to the next source that has their symbol
    /// (as after a refused login), so its connections close; then the connector's action.
    /// Connect starts it again.
    Disconnect,
    /// The connector's action alone (fetch a list it offers), its words shown on the card.
    Run,
}

/// A logo a connector must show while Lines shows its data or is connected to it (a vendor's
/// attribution terms): PNG bytes the connector embeds, one for dark themes and one for light,
/// and the words that stand for it (its alt text).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Logo {
    /// PNG for a dark background.
    pub dark: &'static [u8],
    /// PNG for a light background.
    pub light: &'static [u8],
    pub alt: &'static str,
}

/// What a connector requires Lines to show for it (a source's or a broker's): its logos, in a
/// strip at the bottom of every window while any pane shows its data or it is connected, and
/// on its card in Settings › Connections; and its notices (copyright, trademarks), listed in
/// Settings › About › Notices before Lines' own. Lines draws it; a connector never draws.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attribution {
    pub logos: Vec<Logo>,
    /// One paragraph each, in order (with the current year already in, where one is needed).
    pub notices: Vec<String>,
}

/// Where sources' settings are kept: the app installs one ([`set_settings_store`]). Plain
/// values live in its settings file, secrets in the OS keychain. A read may block briefly (a
/// keychain): it is made on a feed's thread when the source connects, never on the UI's.
pub trait SettingsStore: Send + Sync {
    fn get(&self, source: &str, field: &Field) -> Option<String>;
}

fn store() -> &'static RwLock<Option<Arc<dyn SettingsStore>>> {
    static S: OnceLock<RwLock<Option<Arc<dyn SettingsStore>>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

/// Install where sources' settings come from (the app, at startup).
pub fn set_settings_store(s: Arc<dyn SettingsStore>) {
    *store().write() = Some(s);
}

/// A registered source's setting: its environment variable when that is set and not empty,
/// else the stored value (`None`: no such source or field, or no value). For connectors, in
/// `connect`: a secret read here must never reach a frame, a log or a recording.
pub fn setting(source: &str, key: &str) -> Option<String> {
    let ext = by_name(source)?;
    let field = ext.fields().into_iter().find(|f| f.key == key)?;
    field_setting(source, &field)
}

/// A field's value for its owner (a source, or a broker extension, which describes fields the
/// same way): its environment variable when set, else the stored value. Empty reads as unset.
pub fn field_setting(owner: &str, field: &Field) -> Option<String> {
    if let Some(v) = field
        .env
        .and_then(|e| std::env::var(e).ok())
        .filter(|v| !v.is_empty())
    {
        return Some(v);
    }
    let s = store().read().clone()?;
    s.get(owner, field).filter(|v| !v.is_empty())
}

/// Names the built-in sources use on the command line; an extension can't take them.
pub const RESERVED_NAMES: &[&str] = &["mock", "cqg", "coinbase", "kraken", "replay", "lines"];

/// One connection's transport, object-safe so an extension can supply its own (e.g. several
/// sockets multiplexed into one frame stream). Every type implementing [`Transport`] is one.
///
/// Same rules as [`Transport`]: `recv` must be cancel-safe; `Ok(None)` ends the connection.
pub trait DynTransport: Send {
    fn send_dyn(&mut self, frame: Frame) -> BoxFuture<'_, Result<()>>;
    fn recv_dyn(&mut self) -> BoxFuture<'_, Result<Option<Frame>>>;
    fn request_http_dyn(&mut self, url: String);
}

impl<T: Transport> DynTransport for T {
    fn send_dyn(&mut self, frame: Frame) -> BoxFuture<'_, Result<()>> {
        Box::pin(Transport::send(self, frame))
    }
    fn recv_dyn(&mut self) -> BoxFuture<'_, Result<Option<Frame>>> {
        Box::pin(Transport::recv(self))
    }
    fn request_http_dyn(&mut self, url: String) {
        Transport::request_http(self, url)
    }
}

/// A boxed extension transport, driven by the generic connection loop.
pub struct BoxedTransport(pub Box<dyn DynTransport>);

impl Transport for BoxedTransport {
    async fn send(&mut self, frame: Frame) -> Result<()> {
        self.0.send_dyn(frame).await
    }
    async fn recv(&mut self) -> Result<Option<Frame>> {
        self.0.recv_dyn().await
    }
    fn request_http(&mut self, url: String) {
        self.0.request_http_dyn(url)
    }
}

/// Connection timing for an extension's live connections.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Timing {
    /// How often the driver calls `ProviderSession::keepalive` (the session decides whether a
    /// heartbeat is due).
    pub keepalive_every: Duration,
    /// Treat the connection as dead if nothing arrives for this long.
    pub idle_timeout: Duration,
    /// Panes show the feed stale after this much silence while the market is open.
    pub stale_after: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            keepalive_every: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(30),
            stale_after: Duration::from_secs(5),
        }
    }
}

/// A market-data source registered from outside this crate (decision 0020).
pub trait SourceExtension: Send + Sync + 'static {
    /// The interface version this connector was built against: return [`API_VERSION`].
    fn api_version(&self) -> u32;
    /// The `--source` value, e.g. `"acme"`. Also the local store's directory for this source.
    /// Lowercase ASCII letters, digits and `-`; not one of [`RESERVED_NAMES`].
    fn name(&self) -> &'static str;
    /// One line describing the source in `--help`.
    fn help(&self) -> &'static str;
    /// Extra `--help` text (e.g. how credentials are supplied), shown after the options.
    fn long_help(&self) -> Option<&'static str> {
        None
    }
    /// The provider: id (stored in recordings), protocol, capabilities, which products it
    /// maps and its I/O-free sessions.
    fn provider(&self) -> Arc<dyn Provider>;
    /// The provider a recording of this source replays through ([`Self::decodes`]): by default
    /// [`Self::provider`]. A provider whose sessions share what the live run learned (a plan
    /// the gateway refused, a replay floor) returns one of its own, so decoding a recording in
    /// the same process never changes the live feeds.
    fn recording_provider(&self) -> Arc<dyn Provider> {
        self.provider()
    }
    /// The product shown when no target is given.
    fn default_product(&self) -> ProductId;
    /// Availability beyond [`Provider::supports`]: `Err(reason)` greys the product out in the
    /// UI with that reason. Must never allow what the feed would refuse.
    fn check(&self, product: &Product) -> Result<(), String> {
        let _ = product;
        Ok(())
    }
    /// Whether this extension's provider decodes a recording with this header (replays).
    fn decodes(&self, provider: &str, protocol: &str) -> bool {
        provider == self.provider().id() && protocol == self.provider().protocol()
    }
    /// Open one live connection for `contract` (`None`: the session decides). Runs on the
    /// feed's Tokio runtime; credentials are the extension's business and must never reach
    /// a frame the session sees or the recorder writes.
    fn connect(
        &self,
        product: &Product,
        contract: Option<ContractKey>,
    ) -> BoxFuture<'static, Result<Box<dyn DynTransport>>>;
    fn timing(&self) -> Timing {
        Timing::default()
    }
    /// Keep live data in the local market-data store (decision 0019) unless `--no-store`.
    fn local_store(&self) -> bool {
        true
    }
    /// Whole past trade dates this source can download into the local store ("Download
    /// days…", decision 0030 §8; `crate::download`). `None`: it can't.
    fn past_days(&self) -> Option<Arc<dyn crate::download::PastDays>> {
        None
    }
    /// The settings Settings › Connections shows for this source (decision 0030 §3); read
    /// them with [`setting`].
    fn fields(&self) -> Vec<Field> {
        Vec::new()
    }
    /// What the account's plan allows, in a few words ("live CME futures, depth"), when the
    /// connector knows it. Cheap: no I/O (called while drawing Settings).
    fn plan(&self) -> Option<String> {
        None
    }
    /// Logos and notices Lines must show for this source ([`Attribution`]): read once at
    /// startup. Its data is this source's while its provider's id matches (live, or a replay of
    /// a recording made from it).
    fn attribution(&self) -> Option<Attribution> {
        None
    }
    /// Buttons for this source's card in Settings › Connections ([`SourceAction`]). Cheap: no
    /// I/O (called while drawing).
    fn actions(&self) -> Vec<SourceAction> {
        Vec::new()
    }
    /// Do the connector's part of the action `key` (one of [`Self::actions`]). Called on a
    /// worker thread, never the UI's, and only when the user presses its button, so it may
    /// block and do I/O (fetch a server list); never on its own. `Ok(words)`: shown on the
    /// card (empty: nothing); `Err`: shown as a failure, in plain words.
    fn run_action(&self, key: &str) -> Result<String> {
        bail!("{} has no action {key:?}", self.name())
    }
}

fn table() -> &'static RwLock<Vec<Arc<dyn SourceExtension>>> {
    static T: OnceLock<RwLock<Vec<Arc<dyn SourceExtension>>>> = OnceLock::new();
    T.get_or_init(Default::default)
}

/// Register an extension for this process. Registering the same name again replaces it (so
/// tests can run the entry point repeatedly); a reserved or malformed name is an error.
pub fn register(ext: Arc<dyn SourceExtension>) -> Result<()> {
    let name = ext.name();
    if ext.api_version() != API_VERSION {
        bail!(
            "extension source {name:?} was built for extension interface {}; this build of \
             Lines has {API_VERSION}: rebuild the connector against it",
            ext.api_version()
        );
    }
    let well_formed = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !well_formed {
        bail!("extension source name {name:?}: use lowercase letters, digits and '-'");
    }
    if RESERVED_NAMES.contains(&name) {
        bail!("extension source name {name:?} is taken by a built-in source");
    }
    if let Some(days) = ext.past_days()
        && days.api_version() != crate::download::API_VERSION
    {
        bail!(
            "extension source {name:?} was built for download interface v{}; this Lines \
             speaks v{}: rebuild it against this version",
            days.api_version(),
            crate::download::API_VERSION
        );
    }
    let id = ext.provider().id();
    let mut t = table().write();
    if let Some(other) = t
        .iter()
        .find(|e| e.name() != name && e.provider().id() == id)
    {
        bail!(
            "extensions {name:?} and {:?} both claim provider id {id:?}",
            other.name()
        );
    }
    t.retain(|e| e.name() != name);
    t.push(ext);
    Ok(())
}

/// Every registered extension, in registration order.
pub fn registered() -> Vec<Arc<dyn SourceExtension>> {
    table().read().clone()
}

/// The extension registered under this `--source` name.
pub fn by_name(name: &str) -> Option<Arc<dyn SourceExtension>> {
    table().read().iter().find(|e| e.name() == name).cloned()
}

/// The extension that decodes recordings with this header.
pub fn for_recording(provider: &str, protocol: &str) -> Option<Arc<dyn SourceExtension>> {
    table()
        .read()
        .iter()
        .find(|e| e.decodes(provider, protocol))
        .cloned()
}

/// The extension whose provider has this id.
pub fn by_provider(id: &str) -> Option<Arc<dyn SourceExtension>> {
    table()
        .read()
        .iter()
        .find(|e| e.provider().id() == id)
        .cloned()
}

/// Screenshots: every replay's data counts as this registered source's (`--attribute-as`).
fn replays_as() -> &'static RwLock<Option<String>> {
    static R: OnceLock<RwLock<Option<String>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

/// Screenshots only: replays started from now on show as source `name`'s data (its provider
/// id on their stores), as a recording made from it would; `None` stops it.
pub fn set_replays_as(name: Option<&str>) {
    *replays_as().write() = name.map(str::to_owned);
}

/// The extension source a stored path (`…/store-v1/<source>/…`, decision 0019: the store keeps
/// each source's data, downloaded days included, under its name) was stored from. Pure.
pub fn stored_source(path: &std::path::Path) -> Option<&str> {
    path.ancestors().find_map(|a| {
        let parent = a.parent()?.file_name()?;
        (parent == "store-v1")
            .then(|| a.file_name()?.to_str())
            .flatten()
    })
}

/// Whose data a source's feed holds, when that isn't its decoding provider: the registered
/// extension a stored session replayed from was stored from (its provider id), or the one
/// screenshots attribute replays to. `None`: its provider's own.
pub fn origin(source: &crate::Source) -> Option<&'static str> {
    let crate::Source::Replay { path, .. } = source else {
        return None;
    };
    let named = replays_as().read().clone();
    let name = match named {
        Some(n) => n,
        None if crate::disk::is_stored(path) => stored_source(path)?.to_owned(),
        None => return None,
    };
    by_name(&name).map(|e| e.provider().id())
}

/// A handle on a registered extension, for [`crate::Source::Extension`].
#[derive(Clone)]
pub struct ExtensionSource(pub Arc<dyn SourceExtension>);

impl std::fmt::Debug for ExtensionSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ExtensionSource")
            .field(&self.0.name())
            .finish()
    }
}

impl std::ops::Deref for ExtensionSource {
    type Target = dyn SourceExtension;
    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a field stores: a choice's values, an option list's available ones only, on/off
    /// for a switch; the default is the first (available) value.
    /// A stored path names the source its data was stored from (`store-v1/<source>/…`), at
    /// any depth below it; elsewhere, none.
    #[test]
    fn a_stored_path_names_its_source() {
        let p = std::path::Path::new("data/store-v1/acme/ES-2026Z");
        assert_eq!(stored_source(p), Some("acme"));
        assert_eq!(stored_source(&p.join("2026-11-05.lseg")), Some("acme"));
        assert_eq!(stored_source(std::path::Path::new("data/store-v1")), None);
        assert_eq!(
            stored_source(std::path::Path::new("recordings/x.lfr")),
            None
        );
    }

    #[test]
    fn a_field_allows_only_what_it_offers() {
        const SERVERS: &[Choice] = &[
            Choice::unavailable("Production", "after setup"),
            Choice::new("Test"),
            Choice::new("Paper"),
        ];
        let o = FieldKind::Options(SERVERS);
        assert!(o.allows("Test") && o.allows("Paper"));
        assert!(!o.allows("Production"), "listed, not offered");
        assert!(!o.allows("Other"));
        assert_eq!(o.default_value(), Some("Test"), "the first available");
        const LATER: &[Choice] = &[Choice::unavailable("Later", "after setup")];
        let none = FieldKind::Options(LATER);
        assert_eq!(none.default_value(), None);
        let c = FieldKind::Choice(&["Off", "Test"]);
        assert!(c.allows("Off") && !c.allows("Live"));
        assert_eq!(c.default_value(), Some("Off"));
        assert!(FieldKind::Switch.allows("on") && !FieldKind::Switch.allows("yes"));
        assert!(FieldKind::Text.allows("anything"));
    }
}

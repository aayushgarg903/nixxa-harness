//! The composition root: picks the concrete modules and plugs them into the controller.
//!
//! The brain is Claude ([`AnthropicBrain`]), Gemini, OpenAI, Mistral, Groq or a custom server
//! (the key providers, [`crate::providers`]), a local or OpenRouter model, all with keys in the OS
//! keychain ([`KeychainCredentials`]); or the Stage 2 scripted brain with `--fake`. The sandbox comes from the start-up choice ([`Workplace`]); the store is
//! [`SqliteStore`] (or [`MemoryStore`] with `--fake`, or when the database can't be opened);
//! knowledge is CodeGraph beside the Stage 2 fake.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use nixxa_accounts::cloud::{CloudCli, CloudSource};
use nixxa_accounts::methods::anthropic::{AnthropicIssuer, AnthropicSignInConfig};
use nixxa_accounts::{ENV_ACCOUNT, EnvKey, KeychainConfig, KeychainCredentials, StorageStatus, TokenIssuer};
use nixxa_brain::fake::ScriptedBrain;
use nixxa_brain::{
    AnthropicBrain, AnthropicConfig, ModelInfo, OpenAiCompatBrain, OpenAiCompatConfig, Profile, ServerContext,
};
use nixxa_contracts::{
    AccountInfo, AccountRef, AccountUsage, Brain, BrainError, CloudSession, Credential, Credentials, CredentialsError,
    Knowledge, ProviderId, Revocation, Secret, SessionId, Store, StoreError, WorkspaceInfo,
};
use nixxa_controller::scrub::Scrubber;
use nixxa_controller::{Controller, ControllerConfig, StillConfirmed};
use nixxa_db::SqliteStore;
use nixxa_db::memory::MemoryStore;
#[cfg(test)]
use nixxa_knowledge::fake::FakeKnowledge;
use nixxa_knowledge::{ServerConfig, Sources, Transport};

use crate::cloud::{CLOUDS, CloudKind, CloudPlace, place_setting};
use crate::pins::Pins;
use crate::ports::{ChannelSink, TuiApprovals, UiLink};
use crate::providers::{Hosted, HostedFactory, KEY_PROVIDERS, KeyProvider, hosting, key_provider};
use crate::settings::Settings;
use crate::workplace::Workplace;

/// The provider id of Claude accounts.
pub(crate) const ANTHROPIC: &str = "anthropic";
/// The account a key set up in the TUI is stored as.
pub(crate) const SETUP_LABEL: &str = "default";

/// Describes the workspace at `root` (display name = the directory name).
pub(crate) fn workspace(root: &Path) -> WorkspaceInfo {
    let name = root.file_name().map_or_else(|| root.display().to_string(), |n| n.to_string_lossy().into_owned());
    WorkspaceInfo { name, root: root.to_path_buf() }
}

/// The scripted Stage 2 brain (`--fake`) and its pretend account.
pub(crate) fn scripted() -> (Arc<dyn Brain>, AccountRef) {
    (Arc::new(ScriptedBrain), AccountRef::new("scripted", "default"))
}

/// The store sessions are kept in, and a note for the conversation when history is off.
///
/// * `--fake`: [`MemoryStore`], so the demo never writes the user's history.
/// * Otherwise [`SqliteStore`] at `path` (`<data dir>/nixxa/nixxa.db`). If there is no data
///   directory or the database can't be opened, [`MemoryStore`] with a note saying why and that
///   history is off. This is the one fallback Nixxa makes (D-058): losing history must not stop
///   the user from working, and the note keeps it visible.
pub(crate) async fn store(fake: bool, path: Option<PathBuf>) -> (Arc<dyn Store>, Option<String>) {
    if fake {
        return (Arc::new(MemoryStore::default()), None);
    }
    let Some(path) = path else {
        tracing::warn!("no data directory: history is off");
        let note = "History is off: no data directory was found, so this session won't be saved.";
        return (Arc::new(MemoryStore::default()), Some(note.into()));
    };
    match SqliteStore::open(&path).await {
        Ok(store) => {
            tracing::info!(path = %path.display(), "history database open");
            (Arc::new(store), None)
        }
        Err(err) => {
            tracing::warn!("the history database can't be opened: history is off");
            let note = format!("History is off: {err}. This session won't be saved.");
            (Arc::new(MemoryStore::default()), Some(note))
        }
    }
}

/// The newest session started in `root`, if any (`--continue`).
pub(crate) async fn latest_session(store: &dyn Store, root: &Path) -> Result<Option<SessionId>, StoreError> {
    let sessions = store.list_sessions().await?;
    // Every launch starts a session; one nothing was said in isn't worth continuing.
    Ok(sessions.into_iter().find(|s| s.workspace.root == root && s.first_message.is_some()).map(|s| s.id))
}

/// A controller for `brain` and `account` working in `workplace`, recording to `store`, with the
/// session's knowledge sources, reporting to the UI through `ui`.
pub(crate) fn controller(
    brain: Arc<dyn Brain>,
    account: AccountRef,
    workspace: WorkspaceInfo,
    workplace: &Workplace,
    store: Arc<dyn Store>,
    ui: &UiLink,
    services: Services,
) -> Controller {
    Controller::new(
        brain,
        workplace.sandbox.clone(),
        store,
        services.sources.clone() as Arc<dyn Knowledge>,
        Arc::new(TuiApprovals::new(ui.tx.clone(), ui.auto.clone())),
        Arc::new(ChannelSink::new(ui.tx.clone(), ui.generation.clone())),
        {
            let (place, launch) = (workplace.clone(), workspace.clone());
            let instructions = session_instructions(workplace, &services);
            let mut config = ControllerConfig::new(workspace, account, instructions, services.scrubber);
            config.policy = workplace.policy();
            config.checks = workplace.checks();
            config.own_sources = nixxa_knowledge::Memory::source_ids();
            // Subagents that may edit get a worktree of their own, in a place like the lead's
            // (sandboxed when it is, D-201). The demo makes nothing on the user's machine, so
            // it gives them none.
            if !place.is_fake() {
                config.workers =
                    Some(Arc::new(crate::worker::WorkerPlaces::discover(&launch, place.place.sandboxed())));
            }
            // Read again right before they run: an agent that rewrote the script behind
            // `npm test` in this turn must not have it run as confirmed (D-085).
            config.checks_still_confirmed = Some(StillConfirmed(Arc::new(move |commands: &[String]| {
                match crate::tui::find_checks(&place, &launch) {
                    (Some(found), true) => found.commands == commands,
                    _ => false,
                }
            })));
            config
        },
    )
}

/// The instructions a session starts with: the place's, then what skills list. A source the
/// policy sets to never send contributes nothing, its listing included: the listing is
/// instructions, not a primer, so it is left out here too (D-152).
pub(crate) fn session_instructions(workplace: &Workplace, services: &Services) -> String {
    let mut instructions = workplace.instructions().to_string();
    if workplace.policy().never_sending(&nixxa_contracts::SourceId::new("skills")).is_none() {
        instructions.push_str(&services.instructions);
    }
    instructions
}

/// The user's MCP servers for a session, their credentials taken from `accounts`. A server that
/// can't be set up is left out, and a note says why (never quietly moved between host and
/// sandbox). One set to run in the sandbox runs there (D-147), when this sandbox can start
/// services.
pub(crate) async fn mcp_servers(
    config: &crate::config::Config,
    models: &Models,
    sandbox: &Arc<dyn nixxa_contracts::Sandbox>,
) -> (Vec<ServerConfig>, Vec<String>) {
    use crate::config::{Kind, Run};

    let mut servers = Vec::new();
    let mut notes = Vec::new();
    for server in &config.mcp {
        if server.run == Run::Sandbox {
            let capabilities = sandbox.capabilities();
            match &server.transport {
                // Only an isolated sandbox is a sandbox: in This directory the server would
                // run on the real host with the host's environment, worse than `run = "host"`.
                Kind::Stdio { .. } if !capabilities.services => {
                    notes.push(format!(
                        "MCP server `{}` is set to run in the sandbox, but this sandbox can't start a service: it was not started (use run = \"host\" to run it on the host).",
                        server.name
                    ));
                    continue;
                }
                Kind::Stdio { .. } if !capabilities.isolated => {
                    notes.push(format!(
                        "MCP server `{}` is set to run in the sandbox, but this sandbox isn't isolated (This directory): it was not started, never run on the host instead (use run = \"host\" if you mean that).",
                        server.name
                    ));
                    continue;
                }
                // A remote endpoint has nothing to run locally: the client reaches it from the host.
                Kind::Http { .. } => notes.push(format!(
                    "MCP server `{}` is a remote HTTP endpoint: it is reached from the host, not run in the sandbox.",
                    server.name
                )),
                _ => {}
            }
        }
        let mut given: Vec<(String, Secret)> = Vec::new();
        let mut failed = None;
        for (variable, account) in &server.credentials {
            let secret = match models.credentials.get(account).await {
                Ok(credential) => secret_of(&credential),
                Err(err) => Err(format!("`{account}` can't be read ({err})")),
            };
            match secret {
                Ok(secret) => given.push((variable.clone(), secret)),
                Err(why) => {
                    failed = Some(format!("`{variable}`: {why}"));
                    break;
                }
            }
        }
        if let Some(why) = failed {
            notes.push(format!("MCP server `{}` was not started: {why}.", server.name));
            continue;
        }
        let transport = match &server.transport {
            Kind::Stdio { command, args } if server.run == Run::Sandbox => Transport::Sandbox {
                sandbox: Arc::clone(sandbox),
                command: command.clone(),
                args: args.clone(),
                env: given,
            },
            Kind::Stdio { command, args } => {
                Transport::Stdio { command: command.clone(), args: args.clone(), env: given }
            }
            Kind::Http { url } => {
                let mut key = None;
                for (name, secret) in given {
                    if name.eq_ignore_ascii_case("authorization") {
                        key = Some(secret);
                    } else {
                        notes.push(format!(
                            "MCP server `{}`: `{name}` isn't sent; an HTTP server takes only `Authorization`.",
                            server.name
                        ));
                    }
                }
                Transport::Http { url: url.clone(), key }
            }
        };
        servers.push(ServerConfig { name: server.name.clone(), transport, read_only: server.read_only });
    }
    (servers, notes)
}

/// The one secret a credential gives, if it is one a server can take.
fn secret_of(credential: &Credential) -> Result<Secret, String> {
    match credential {
        Credential::ApiKey(secret) => Ok(secret.clone()),
        Credential::BearerToken { token, .. } => Ok(token.clone()),
        Credential::CloudSession(CloudSession::Bearer { token, .. }) => Ok(token.clone()),
        Credential::CloudSession(_) => Err("an AWS cloud session has three parts, not one key".into()),
        Credential::CloudProfile { .. } => Err("a cloud profile has no key until a session is fetched".into()),
        Credential::Local { .. } => Err("a local server has no key".into()),
    }
}

/// The provider id of local-model accounts.
pub(crate) const LOCAL: &str = "local";
/// The provider id of OpenRouter accounts (signed in through the browser).
pub(crate) const OPENROUTER: &str = nixxa_accounts::methods::openrouter::PROVIDER;
/// Setting: the account sessions start with.
const ACTIVE_ACCOUNT: &str = "active_account";

/// Setting: the model an account thinks with (every provider that has a choice of models).
fn model_setting(account: &AccountRef) -> String {
    format!("model.{account}")
}

/// Setting: a local account's model profile, as JSON (#13, D-110).
fn profile_setting(account: &AccountRef) -> String {
    format!("profile.{account}")
}

/// Setting: the URL of a custom server's account.
fn url_setting(account: &AccountRef) -> String {
    format!("url.{account}")
}

/// Makes a local-model brain (the network in production, recorded responses in tests).
type LocalFactory =
    dyn Fn(Arc<dyn Credentials>, OpenAiCompatConfig) -> Result<OpenAiCompatBrain, BrainError> + Send + Sync;

/// The brains Nixxa can think with, and the keychain their accounts live in.
pub(crate) struct Models {
    pub(crate) anthropic: Arc<AnthropicBrain>,
    pub(crate) credentials: Arc<KeychainCredentials>,
    local: Arc<LocalFactory>,
    hosted: Arc<HostedFactory>,
    /// The accounts pinned to workspaces (D-105); `None` without a data directory.
    pub(crate) pins: Option<Pins>,
    /// Where cloud accounts' sessions come from (D-114): the clouds' own tools.
    cloud: Vec<Arc<dyn CloudSource>>,
}

/// One row of the accounts screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AccountRow {
    pub(crate) info: AccountInfo,
    /// The model it thinks with, when one is chosen.
    pub(crate) model: Option<String>,
    /// What it has used, over every session.
    pub(crate) usage: Option<AccountUsage>,
    /// Sessions start with it (unless a workspace is pinned to another).
    pub(crate) default: bool,
    /// Pinned to the directory Nixxa runs in.
    pub(crate) pinned_here: bool,
    /// From an environment variable: read-only.
    pub(crate) env: bool,
}

/// What a local account's profile screen starts from.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProfileData {
    pub(crate) account: AccountRef,
    pub(crate) model: String,
    pub(crate) profile: Profile,
    /// The preset for the model, if there is one.
    pub(crate) preset: Option<(&'static str, Profile)>,
    /// What the server says about the model's context, or why it couldn't be asked.
    pub(crate) context: Result<ServerContext, String>,
}

/// The provider Context7's key is saved under (and its environment account's).
const DOCS_PROVIDER: &str = "context7";

/// What a session is given beyond its brain, place and store.
pub(crate) struct Services {
    /// Scrubs what leaves for the model (D-074).
    pub(crate) scrubber: Arc<Scrubber>,
    /// Every source of the session as one set, built by the caller so the knowledge panel
    /// (`ctrl-k`, D-148) holds the same handle the controller reads.
    pub(crate) sources: Arc<Sources>,
    /// The user's memory and vault (Stage 11), and skills (Stage 12), or the Stage 2 fake
    /// under `--fake`. Kept for the write-back at the end of a session (D-141).
    pub(crate) personal: Vec<Arc<dyn Knowledge>>,
    /// What skills add to the agent's instructions (Stage 12); empty when there are none.
    pub(crate) instructions: String,
    /// The mode the screen shows, the controller's first command (D-163).
    pub(crate) mode: nixxa_contracts::ApprovalMode,
}

/// What the accounts screen shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Overview {
    pub(crate) rows: Vec<AccountRow>,
    /// Usage of accounts that no longer exist (removed, or renamed since: usage keeps the name it
    /// was recorded under), so the totals aren't lost.
    pub(crate) gone: Vec<AccountUsage>,
    /// Why some of it couldn't be read (usage, pins), shown instead of guessing.
    pub(crate) problems: Vec<String>,
}

impl Models {
    fn env_keys(settings: &Settings) -> Vec<EnvKey> {
        settings
            .env_keys
            .iter()
            .map(|(provider, secret)| (*provider, secret))
            .chain(settings.docs_key.as_ref().map(|secret| (DOCS_PROVIDER, secret)))
            .map(|(provider, secret)| EnvKey { provider: ProviderId::new(provider), secret: secret.clone() })
            .collect()
    }

    /// The real thing: the OS keychain and the network.
    pub(crate) fn new(settings: &Settings) -> Result<Self, String> {
        let env_keys = Self::env_keys(settings);
        let cloud = CloudCli::all();
        // Anthropic sign-ins (D-136) renew and revoke through this; it does nothing until an
        // Anthropic sign-in account exists.
        let issuer: Arc<dyn TokenIssuer> = Arc::new(
            AnthropicIssuer::new(AnthropicSignInConfig::default())
                .map_err(|err| format!("could not set up Anthropic sign-in: {err}"))?,
        );
        let accounts = KeychainConfig {
            env_keys,
            lock_file: crate::paths::accounts_lock(),
            issuers: vec![issuer],
            cloud: cloud.clone(),
        };
        let credentials = Arc::new(KeychainCredentials::new(accounts));
        let anthropic = AnthropicBrain::new(credentials.clone(), config(settings))
            .map_err(|err| format!("could not set up the Anthropic client: {err}"))?;
        Ok(Self {
            anthropic: Arc::new(anthropic),
            credentials,
            local: Arc::new(OpenAiCompatBrain::new),
            hosted: Arc::new(Hosted::real),
            pins: crate::paths::pins_file().map(Pins::at),
            cloud,
        })
    }

    /// Whether accounts can be kept, and if not, why.
    pub(crate) async fn storage(&self) -> StorageStatus {
        self.credentials.storage_status().await
    }

    /// Moves the encrypted file's accounts into the keychain, which works again (D-090). What
    /// happened, or why not, in words.
    pub(crate) async fn import_vault(&self, passphrase: Secret) -> Result<String, String> {
        let path = crate::paths::accounts_file().ok_or("there is no data directory")?;
        let report = self.credentials.import_encrypted_file(&path, passphrase).await.map_err(|err| match err {
            CredentialsError::Invalid(why) | CredentialsError::Storage(why) => why,
            other => other.to_string(),
        })?;
        tracing::info!(moved = report.moved.len(), kept = report.kept.len(), "encrypted file moved into the keychain");
        let names = |list: &[AccountRef]| list.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
        let mut note = format!("Moved {} into the keychain and deleted {}.", names(&report.moved), path.display());
        if report.moved.is_empty() {
            note = format!("Nothing to move; deleted {}.", path.display());
        }
        if !report.kept.is_empty() {
            note.push_str(&format!(
                " The keychain already had {}, so its own were kept and the file's weren't moved.",
                names(&report.kept)
            ));
        }
        Ok(note)
    }

    /// Keeps the accounts in the encrypted file from now on (D-090). Errors in words.
    pub(crate) async fn use_vault(&self, passphrase: Secret, create: bool) -> Result<PathBuf, String> {
        let path = crate::paths::accounts_file().ok_or("there is no data directory to keep the file in")?;
        self.credentials.use_encrypted_file(&path, passphrase, create).await.map_err(|err| match err {
            CredentialsError::Invalid(why) | CredentialsError::Storage(why) => why,
            other => other.to_string(),
        })?;
        tracing::info!(file = %path.display(), created = create, "accounts kept in the encrypted file");
        Ok(path)
    }

    /// The account to start a session with: the one last set up, else the Anthropic default
    /// (a stored key or `ANTHROPIC_API_KEY`), else the local default.
    pub(crate) async fn start_account(&self) -> Option<AccountRef> {
        let accounts = self.credentials.list(None).await.unwrap_or_default();
        let exists = |account: &AccountRef| accounts.iter().any(|a| &a.account == account);
        if let Ok(Some(active)) = self.credentials.setting(ACTIVE_ACCOUNT).await {
            if let Ok(account) = active.parse::<AccountRef>() {
                if exists(&account) {
                    return Some(account);
                }
            }
        }
        let key_providers = KEY_PROVIDERS.map(|p| p.id);
        let clouds = CLOUDS.map(CloudKind::id);
        for provider in [ANTHROPIC].iter().chain(&key_providers).chain(&clouds).chain(&[LOCAL, OPENROUTER]) {
            if let Some(account) = accounts.iter().find(|a| a.account.provider.as_str() == *provider && a.is_default) {
                return Some(account.account.clone());
            }
        }
        None
    }

    /// The account pinned to `here`, if it still exists (D-105). A pin to an account that is gone,
    /// or a pins file that can't be read, is said, never skipped quietly.
    pub(crate) async fn pinned(&self, here: &Path) -> Result<Option<AccountRef>, String> {
        let Some(pins) = &self.pins else { return Ok(None) };
        let pins = pins.clone();
        let here = here.to_path_buf();
        let pinned = tokio::task::spawn_blocking(move || pins.get(&here)).await.map_err(|err| err.to_string())??;
        let Some(account) = pinned else { return Ok(None) };
        let accounts = self.credentials.list(Some(&account.provider)).await.unwrap_or_default();
        if accounts.iter().any(|a| a.account == account) {
            Ok(Some(account))
        } else {
            Err(format!(
                "This directory is pinned to {account}, which no longer exists; starting with the default. Unpin it \
                 in the accounts screen (/connect)."
            ))
        }
    }

    /// The model an account thinks with, when one is chosen.
    async fn model_of(&self, account: &AccountRef) -> Option<String> {
        let saved = self.credentials.setting(&model_setting(account)).await.ok().flatten();
        if account.provider.as_str() == ANTHROPIC {
            return saved.or_else(|| Some(self.anthropic.describe().model));
        }
        saved
    }

    /// Everything the accounts screen shows: each account with its model and what it has used,
    /// which one sessions start with, and which is pinned to `here`.
    pub(crate) async fn overview(&self, store: &dyn Store, here: &Path) -> Result<Overview, String> {
        let accounts = self.credentials.list(None).await.map_err(|err| err.to_string())?;
        let mut problems = Vec::new();
        let usage = store.usage_by_account().await.unwrap_or_else(|err| {
            problems.push(format!("what each account used couldn't be read: {err}"));
            Vec::new()
        });
        let pinned = match &self.pins {
            Some(pins) => {
                let (pins, here) = (pins.clone(), here.to_path_buf());
                match tokio::task::spawn_blocking(move || pins.get(&here)).await {
                    Ok(Ok(pinned)) => pinned,
                    Ok(Err(why)) => {
                        problems.push(why);
                        None
                    }
                    Err(err) => {
                        problems.push(err.to_string());
                        None
                    }
                }
            }
            None => None,
        };
        let default = self.start_account().await;
        let mut rows = Vec::new();
        for info in accounts {
            let account = info.account.clone();
            rows.push(AccountRow {
                model: self.model_of(&account).await,
                usage: usage.iter().find(|u| u.account == account).cloned(),
                default: default.as_ref() == Some(&account),
                pinned_here: pinned.as_ref() == Some(&account),
                env: account.account == ENV_ACCOUNT,
                info,
            });
        }
        let gone = usage.into_iter().filter(|u| !rows.iter().any(|r| r.info.account == u.account)).collect();
        Ok(Overview { rows, gone, problems })
    }

    /// Sessions start with `account` from now on (unless a workspace is pinned to another).
    pub(crate) async fn make_default(&self, account: &AccountRef) -> Result<(), String> {
        self.credentials.set_setting(ACTIVE_ACCOUNT, Some(&account.to_string())).await.map_err(|err| err.to_string())
    }

    /// Pins `account` to `here`, or unpins it (D-105).
    pub(crate) async fn pin(&self, here: &Path, account: Option<AccountRef>) -> Result<(), String> {
        let pins = self.pins.clone().ok_or("there is no data directory to keep pins in")?;
        let here = here.to_path_buf();
        tokio::task::spawn_blocking(move || pins.set(&here, account.as_ref())).await.map_err(|err| err.to_string())?
    }

    /// Renames an account; its pins follow it.
    pub(crate) async fn rename(&self, account: &AccountRef, label: &str) -> Result<AccountInfo, String> {
        let info = self.credentials.rename(account, label).await.map_err(|err| err.to_string())?;
        if let Some(pins) = self.pins.clone() {
            let (from, to) = (account.clone(), info.account.clone());
            tokio::task::spawn_blocking(move || pins.renamed(&from, &to))
                .await
                .map_err(|err| err.to_string())?
                .map_err(|why| format!("Renamed, but its pins couldn't follow: {why}"))?;
        }
        tracing::info!(from = %account, to = %info.account, "account renamed");
        Ok(info)
    }

    /// Removes an account (revoking its sign-in where the provider can), with its pins; if
    /// sessions started with it, they start with no account chosen. What happened, in words.
    pub(crate) async fn remove(&self, account: &AccountRef) -> Result<String, String> {
        let revocation = self.credentials.remove(account).await.map_err(|err| err.to_string())?;
        tracing::info!(account = %account, "account removed");
        let mut said = format!("Removed {account}.");
        match revocation {
            Revocation::NotApplicable => {}
            Revocation::Revoked => said.push_str(" Its sign-in was revoked."),
            Revocation::Unsupported { what_to_do } => said.push_str(&format!(" {what_to_do}")),
            Revocation::Failed { why } => {
                said.push_str(&format!(" Its sign-in couldn't be revoked ({why}); revoke it on the provider's site."))
            }
        }
        if self.credentials.setting(ACTIVE_ACCOUNT).await.ok().flatten().as_deref() == Some(&account.to_string()) {
            self.credentials.set_setting(ACTIVE_ACCOUNT, None).await.map_err(|err| err.to_string())?;
        }
        if let Some(pins) = self.pins.clone() {
            let gone = account.clone();
            match tokio::task::spawn_blocking(move || pins.forget(&gone)).await.map_err(|err| err.to_string())? {
                Ok(0) => {}
                Ok(n) => said.push_str(&format!(" Unpinned it from {n} director{}.", if n == 1 { "y" } else { "ies" })),
                Err(why) => said.push_str(&format!(" Its pins couldn't be removed: {why}")),
            }
        }
        Ok(said)
    }

    /// The brain for an account, from its provider.
    pub(crate) async fn brain_for(&self, account: &AccountRef) -> Result<Arc<dyn Brain>, String> {
        self.brain_for_model(account, None).await
    }

    /// The brain for an account as if it thought with `model` (else the model chosen for it, or
    /// the provider's own).
    async fn brain_for_model(&self, account: &AccountRef, model: Option<&str>) -> Result<Arc<dyn Brain>, String> {
        let saved = |account: &AccountRef| {
            let account = account.clone();
            async move { self.credentials.setting(&model_setting(&account)).await.map_err(|err| err.to_string()) }
        };
        // The profile's context window is the model's real one, for every provider: the
        // provider defaults are only guesses (D-109, D-192).
        let profile = self.profile(account).await?;
        let window = profile.context_window;
        match account.provider.as_str() {
            ANTHROPIC => {
                let chosen = match model {
                    Some(model) => Some(model.to_string()),
                    None => saved(account).await?,
                };
                let brain: Arc<dyn Brain> = match (chosen, window) {
                    (Some(model), Some(window)) => Arc::new(self.anthropic.with_model(model).with_context(window)),
                    (Some(model), None) => Arc::new(self.anthropic.with_model(model)),
                    (None, Some(window)) => Arc::new(self.anthropic.with_context(window)),
                    (None, None) => self.anthropic.clone(),
                };
                Ok(brain)
            }
            LOCAL => {
                let model = match model {
                    Some(model) => Some(model.to_string()),
                    None => saved(account).await?,
                }
                .ok_or_else(|| format!("no model is chosen for {account} yet"))?;
                let brain = (self.local)(self.credentials.clone(), OpenAiCompatConfig::local(model, profile))
                    .map_err(|err| format!("could not set up the local model client: {err}"))?;
                Ok(Arc::new(brain))
            }
            OPENROUTER => {
                let model = match model {
                    Some(model) => Some(model.to_string()),
                    None => saved(account).await?,
                }
                .ok_or_else(|| format!("no model is chosen for {account} yet"))?;
                let brain = (self.local)(self.credentials.clone(), OpenAiCompatConfig::openrouter(model))
                    .map_err(|err| format!("could not set up the OpenRouter client: {err}"))?;
                Ok(Arc::new(brain))
            }
            other if CloudKind::of(other).is_some() => {
                let setting =
                    |key: String| async move { self.credentials.setting(&key).await.map_err(|err| err.to_string()) };
                let model = match model {
                    Some(model) => model.to_string(),
                    None => setting(model_setting(account))
                        .await?
                        .ok_or_else(|| format!("no model is chosen for {account} yet"))?,
                };
                let place = setting(place_setting(account)).await?.ok_or_else(|| {
                    format!("{account} doesn't say where it points (its region, project or endpoint)")
                })?;
                let place: CloudPlace = serde_json::from_str(&place)
                    .map_err(|err| format!("where {account} points can't be read: {err}"))?;
                let brain = (self.hosted)(self.credentials.clone(), place.hosting(&model).with_context(window))
                    .map_err(|err| format!("could not set up the {} client: {err}", place.kind().name()))?;
                Ok(brain.brain())
            }
            other => {
                let provider = key_provider(other).ok_or_else(|| format!("Nixxa can't use {other} accounts yet"))?;
                let setting =
                    |key: String| async move { self.credentials.setting(&key).await.map_err(|err| err.to_string()) };
                let model = match model {
                    Some(model) => model.to_string(),
                    None => setting(model_setting(account))
                        .await?
                        .ok_or_else(|| format!("no model is chosen for {account} yet"))?,
                };
                let url = setting(url_setting(account)).await?;
                let hosting = hosting(provider, &model, url.as_deref())?.with_context(window);
                let brain = (self.hosted)(self.credentials.clone(), hosting)
                    .map_err(|err| format!("could not set up the {} client: {err}", provider.name))?;
                Ok(brain.brain())
            }
        }
    }

    /// The models an account can think with, for the accounts screen's model picker. Cloud
    /// accounts have none to pick: their model is the deployment named when they were added.
    pub(crate) async fn list_account_models(&self, account: &AccountRef) -> Result<Vec<ModelInfo>, String> {
        match account.provider.as_str() {
            ANTHROPIC => self.anthropic.list_models(account).await.map_err(|err| err.to_string()),
            LOCAL => {
                let url = self.local_url(account).await.ok_or_else(|| format!("{account} has no server URL saved"))?;
                self.list_local_models(&url).await
            }
            OPENROUTER => match self.credentials.get(account).await.map_err(|err| err.to_string())? {
                Credential::BearerToken { token, .. } => self.list_openrouter_models(&token).await,
                _ => Err(format!("{account} is not an OpenRouter sign-in")),
            },
            other if CloudKind::of(other).is_some() => Err(format!(
                "{account} points at a cloud: its model is the deployment you named when you added it. Remove it and add it again to change it."
            )),
            other => {
                let provider =
                    key_provider(other).ok_or_else(|| format!("Nixxa can't choose a model for {other} accounts"))?;
                let key = match self.credentials.get(account).await.map_err(|err| err.to_string())? {
                    Credential::ApiKey(key) => key,
                    _ => return Err(format!("{account} is not a key account")),
                };
                let url = self.credentials.setting(&url_setting(account)).await.ok().flatten();
                self.list_key_models(provider, &key, url.as_deref()).await
            }
        }
    }

    /// Checks `model` with the account's provider, then saves it as the account's model (used
    /// from its next turn on). Errors in words.
    pub(crate) async fn save_account_model(&self, account: &AccountRef, model: &str) -> Result<AccountRef, String> {
        // Claude's Models API says whether the model exists, for free. The others' models were
        // just listed by the provider itself, so the choice is one it offers.
        if account.provider.as_str() == ANTHROPIC {
            self.anthropic.with_model(model).verify(account).await.map_err(|err| match err {
                BrainError::Auth(message) => format!("Anthropic refused the model `{model}`: {message}"),
                BrainError::Network(message) => format!("Couldn't reach Anthropic: {message}"),
                BrainError::RateLimited { .. } => "Anthropic is rate limiting; try again in a moment.".into(),
                other => other.to_string(),
            })?;
        }
        self.credentials
            .set_setting(&model_setting(account), Some(model))
            .await
            .map_err(|err| format!("Couldn't save the model choice: {err}"))?;
        tracing::info!(account = %account, "model changed");
        Ok(account.clone())
    }

    /// A brain for a key that isn't saved yet, through a throwaway in-memory account.
    async fn key_probe(
        &self,
        provider: KeyProvider,
        key: &Secret,
        url: Option<&str>,
        model: &str,
    ) -> Result<(Hosted, AccountRef), String> {
        if key.expose().is_empty() || key.expose().chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("That doesn't look like an API key: it is empty or contains spaces.".into());
        }
        let account = AccountRef::new(provider.id, SETUP_LABEL);
        let scratch = Arc::new(KeychainCredentials::in_memory(KeychainConfig::default()));
        scratch.add(account.clone(), Credential::ApiKey(key.clone())).await.map_err(|err| err.to_string())?;
        let brain = (self.hosted)(scratch, hosting(provider, model, url)?)
            .map_err(|err| format!("could not set up the {} client: {err}", provider.name))?;
        Ok((brain, account))
    }

    /// The models a key provider offers this key, for the picker. Listing is the free check of
    /// the key: a bad key fails here, before anything is saved.
    pub(crate) async fn list_key_models(
        &self,
        provider: KeyProvider,
        key: &Secret,
        url: Option<&str>,
    ) -> Result<Vec<ModelInfo>, String> {
        let (brain, account) = self.key_probe(provider, key, url, "").await?;
        brain.list_models(&account).await.map_err(|err| local_words(&err))
    }

    /// Checks the key and that the provider offers `model`, then saves the key as
    /// `<provider>:default` (with the server's URL for a custom one) and makes it the account
    /// sessions start with.
    pub(crate) async fn save_key_provider(
        &self,
        provider: KeyProvider,
        key: Secret,
        url: Option<String>,
        model: &str,
    ) -> Result<AccountInfo, String> {
        let (brain, account) = self.key_probe(provider, &key, url.as_deref(), model).await?;
        if let Err(err) = brain.verify(&account).await {
            tracing::warn!(provider = provider.id, reason = kind(&err), "key or model check failed");
            return Err(local_words(&err));
        }
        let info = self.credentials.add(account.clone(), Credential::ApiKey(key)).await.map_err(|err| match err {
            CredentialsError::Storage(message) => {
                format!("The key works, but it couldn't be stored ({message}).")
            }
            other => other.to_string(),
        })?;
        let saved = async {
            self.credentials.set_setting(&url_setting(&account), url.as_deref()).await?;
            self.credentials.set_setting(&model_setting(&account), Some(model)).await?;
            self.credentials.set_setting(ACTIVE_ACCOUNT, Some(&account.to_string())).await
        };
        saved.await.map_err(|err| format!("Couldn't save the model choice: {err}"))?;
        tracing::info!(account = %account, "account saved");
        Ok(info)
    }

    /// A cloud account (D-114): a session from the cloud's tool for the profile, and a short
    /// request to the model where the account points, through a throwaway in-memory account
    /// first; then the account is stored (the profile's name, where it points, the model), never
    /// the session.
    pub(crate) async fn save_cloud(
        &self,
        profile: &str,
        place: CloudPlace,
        model: &str,
    ) -> Result<AccountInfo, String> {
        let cloud = place.kind();
        let account = AccountRef::new(cloud.id(), SETUP_LABEL);
        let credential = Credential::CloudProfile { profile: profile.to_string() };
        let scratch = Arc::new(KeychainCredentials::in_memory(KeychainConfig {
            cloud: self.cloud.clone(),
            ..KeychainConfig::default()
        }));
        scratch.add(account.clone(), credential.clone()).await.map_err(|err| err.to_string())?;
        let brain = (self.hosted)(scratch, place.hosting(model))
            .map_err(|err| format!("could not set up the {} client: {err}", cloud.name()))?;
        if let Err(err) = brain.verify(&account).await {
            tracing::warn!(provider = cloud.id(), reason = kind(&err), "cloud account check failed");
            return Err(err.to_string());
        }
        let info = self.credentials.add(account.clone(), credential).await.map_err(|err| err.to_string())?;
        let place = serde_json::to_string(&place).map_err(|err| err.to_string())?;
        let saved = async {
            self.credentials.set_setting(&place_setting(&account), Some(&place)).await?;
            self.credentials.set_setting(&model_setting(&account), Some(model)).await?;
            self.credentials.set_setting(ACTIVE_ACCOUNT, Some(&account.to_string())).await
        };
        saved.await.map_err(|err| format!("Couldn't save where the account points: {err}"))?;
        tracing::info!(account = %account, "cloud account saved");
        Ok(info)
    }

    /// Context7's API key: its default account's, from the keychain or from `CONTEXT7_API_KEY`.
    /// None when there is no account, which Context7 allows at a lower rate.
    pub(crate) async fn docs_key(&self) -> Result<Option<Secret>, String> {
        let provider = ProviderId::new(DOCS_PROVIDER);
        let Some(account) = self.credentials.default_account(&provider).await.map_err(|err| err.to_string())? else {
            return Ok(None);
        };
        match self.credentials.get(&account).await.map_err(|err| err.to_string())? {
            Credential::ApiKey(key) => Ok(Some(key)),
            _ => Err(format!("`{account}` is not an API key")),
        }
    }

    /// The account for a provider's key from the environment (`GEMINI_API_KEY`…): read-only,
    /// so only its model choice is ever saved (D-102).
    fn env_client(
        credentials: Arc<dyn Credentials>,
        hosted: &HostedFactory,
        provider: KeyProvider,
        model: &str,
    ) -> Result<(Hosted, AccountRef), String> {
        let account = AccountRef::new(provider.id, ENV_ACCOUNT);
        let brain = hosted(credentials, hosting(provider, model, None)?)
            .map_err(|err| format!("could not set up the {} client: {err}", provider.name))?;
        Ok((brain, account))
    }

    /// CI uses the same read-only accounts without an OS keychain, picker or saved choice.
    pub(crate) async fn for_ci(
        settings: &Settings,
        scrubber: &Scrubber,
        hosted: &HostedFactory,
    ) -> Result<(Arc<dyn Brain>, AccountRef), String> {
        let credentials = Arc::new(KeychainCredentials::in_memory(KeychainConfig {
            env_keys: Self::env_keys(settings),
            ..KeychainConfig::default()
        }));
        scrubber.set_known(credentials.fingerprints().await.map_err(|_| "cannot fingerprint CI credentials")?);
        if settings.fake {
            return Ok(scripted());
        }
        let selected = settings.run.as_ref().and_then(|run| run.provider.as_deref());
        let provider = match (selected, settings.env_keys.as_slice()) {
            (_, []) => {
                let names = crate::settings::ENV_VARS.map(|(_, name)| name).join(", ");
                return Err(format!("set a provider key ({names}) or use --fake"));
            }
            (None, [(id, _)]) => *id,
            (None, _) => return Err("multiple provider keys set: use --provider or supply only one key".into()),
            (Some(id), keys) if keys.iter().any(|(name, _)| *name == id) => id,
            (Some(_), _) => return Err("no environment key for the selected --provider".into()),
        };
        if provider == ANTHROPIC {
            let brain = hosted(credentials, crate::providers::Hosting::Anthropic(Box::new(config(settings))))
                .map_err(|err| format!("could not set up the Anthropic client: {err}"))?;
            return Ok((brain.brain(), AccountRef::new(ANTHROPIC, ENV_ACCOUNT)));
        }
        let provider = key_provider(provider).ok_or("unsupported CI provider")?;
        let model = settings.model.as_deref().ok_or_else(|| format!("set NIXXA_MODEL for {}", provider.name))?;
        let (brain, account) = Self::env_client(credentials, hosted, provider, model)?;
        Ok((brain.brain(), account))
    }

    /// The models a provider offers the key in the environment, for the picker. The key is
    /// read from the environment account; it is never typed or stored.
    pub(crate) async fn list_env_models(&self, provider: KeyProvider) -> Result<Vec<ModelInfo>, String> {
        let (brain, account) = Self::env_client(self.credentials.clone(), &*self.hosted, provider, "")?;
        brain.list_models(&account).await.map_err(|err| local_words(&err))
    }

    /// Checks that the provider offers `model` to the key in the environment, then saves the
    /// model choice for `<provider>:env` and makes it the account sessions start with. The key
    /// itself is never written anywhere.
    pub(crate) async fn save_env_model(&self, provider: KeyProvider, model: &str) -> Result<AccountInfo, String> {
        let (brain, account) = Self::env_client(self.credentials.clone(), &*self.hosted, provider, model)?;
        if let Err(err) = brain.verify(&account).await {
            tracing::warn!(provider = provider.id, reason = kind(&err), "environment key or model check failed");
            return Err(local_words(&err));
        }
        let saved = async {
            self.credentials.set_setting(&model_setting(&account), Some(model)).await?;
            self.credentials.set_setting(ACTIVE_ACCOUNT, Some(&account.to_string())).await
        };
        saved.await.map_err(|err| format!("Couldn't save the model choice: {err}"))?;
        let accounts = self.credentials.list(Some(&account.provider)).await.map_err(|err| err.to_string())?;
        let info = accounts
            .into_iter()
            .find(|a| a.account == account)
            .ok_or_else(|| format!("the {} key is no longer in the environment", provider.name))?;
        tracing::info!(account = %account, "model chosen for the environment key");
        Ok(info)
    }

    /// The key provider whose environment key `account` is, when it has no model chosen yet.
    pub(crate) fn env_provider(account: &AccountRef) -> Option<KeyProvider> {
        (account.account == ENV_ACCOUNT).then(|| key_provider(account.provider.as_str())).flatten()
    }

    /// A brain for a signed-in key that isn't saved yet, through a throwaway in-memory account.
    async fn openrouter_probe(&self, key: &Secret, model: &str) -> Result<(OpenAiCompatBrain, AccountRef), String> {
        let account = AccountRef::new(OPENROUTER, SETUP_LABEL);
        let scratch = Arc::new(KeychainCredentials::in_memory(KeychainConfig::default()));
        let token = Credential::BearerToken { token: key.clone(), expires_at: None, refresh: None };
        scratch.add(account.clone(), token).await.map_err(|err| err.to_string())?;
        let brain = (self.local)(scratch, OpenAiCompatConfig::openrouter(model))
            .map_err(|err| format!("could not set up the OpenRouter client: {err}"))?;
        Ok((brain, account))
    }

    /// OpenRouter's models, for the picker (setup keeps the ones that can use tools).
    pub(crate) async fn list_openrouter_models(&self, key: &Secret) -> Result<Vec<ModelInfo>, String> {
        let (brain, account) = self.openrouter_probe(key, "").await?;
        brain.list_models(&account).await.map_err(|err| local_words(&err))
    }

    /// Checks the signed-in key and that OpenRouter offers `model`, then saves the key as
    /// `openrouter:default` with that model and makes it the account sessions start with.
    pub(crate) async fn save_openrouter(&self, key: Secret, model: &str) -> Result<AccountInfo, String> {
        let (brain, account) = self.openrouter_probe(&key, model).await?;
        if let Err(err) = brain.verify(&account).await {
            tracing::warn!("OpenRouter key or model check failed");
            return Err(local_words(&err));
        }
        let token = Credential::BearerToken { token: key, expires_at: None, refresh: None };
        let info = self.credentials.add(account.clone(), token).await.map_err(|err| match err {
            CredentialsError::Storage(message) => {
                format!("Signed in, but the OS keychain couldn't store the key ({message}).")
            }
            other => other.to_string(),
        })?;
        let saved = async {
            self.credentials.set_setting(&model_setting(&account), Some(model)).await?;
            self.credentials.set_setting(ACTIVE_ACCOUNT, Some(&account.to_string())).await
        };
        saved.await.map_err(|err| format!("Couldn't save the model choice: {err}"))?;
        tracing::info!(account = %account, "OpenRouter account saved");
        Ok(info)
    }

    /// Saves an Anthropic sign-in's credential (D-136): a Claude subscription token as
    /// `anthropic:claude`, or the API key the Console flow created as `anthropic:console`, and
    /// makes it the account sessions start with. Nothing is checked live here: the sign-in
    /// already proved the account.
    pub(crate) async fn save_anthropic_sign_in(&self, credential: Credential) -> Result<AccountInfo, String> {
        let label = match &credential {
            Credential::BearerToken { .. } => "claude",
            Credential::ApiKey(_) => "console",
            other => {
                return Err(format!("Anthropic sign-in produced {:?}, which can't be saved", other.method()));
            }
        };
        let account = AccountRef::new(ANTHROPIC, label);
        let info = self.credentials.add(account.clone(), credential).await.map_err(|err| match err {
            CredentialsError::Storage(message) => {
                format!("Signed in, but the OS keychain couldn't store it ({message}).")
            }
            other => other.to_string(),
        })?;
        self.credentials
            .set_setting(ACTIVE_ACCOUNT, Some(&account.to_string()))
            .await
            .map_err(|err| format!("Couldn't save the account choice: {err}"))?;
        tracing::info!(account = %account, "Anthropic sign-in account saved");
        Ok(info)
    }

    /// A local account's server URL.
    pub(crate) async fn local_url(&self, account: &AccountRef) -> Option<String> {
        match self.credentials.get(account).await {
            Ok(Credential::Local { base_url }) => Some(base_url),
            _ => None,
        }
    }

    /// A brain for a server that isn't saved yet, through a throwaway in-memory account.
    async fn probe(&self, url: &str, model: &str) -> Result<(OpenAiCompatBrain, AccountRef), String> {
        let account = AccountRef::new(LOCAL, SETUP_LABEL);
        let scratch = Arc::new(KeychainCredentials::in_memory(KeychainConfig::default()));
        scratch
            .add(account.clone(), Credential::Local { base_url: url.to_string() })
            .await
            .map_err(|err| err.to_string())?;
        let brain = (self.local)(scratch, OpenAiCompatConfig::new(LOCAL, model))
            .map_err(|err| format!("could not set up the local model client: {err}"))?;
        Ok((brain, account))
    }

    /// The models a local server offers (setup's model picker).
    pub(crate) async fn list_local_models(&self, url: &str) -> Result<Vec<ModelInfo>, String> {
        let (brain, account) = self.probe(url, "").await?;
        brain.list_models(&account).await.map_err(|err| local_words(&err))
    }

    /// Checks the server offers `model`, then saves the server as `local:default` with that
    /// model and makes it the account sessions start with.
    pub(crate) async fn save_local(&self, url: &str, model: &str) -> Result<AccountInfo, String> {
        let (brain, account) = self.probe(url, model).await?;
        if let Err(err) = brain.verify(&account).await {
            tracing::warn!("local model check failed");
            return Err(local_words(&err));
        }
        let info = self
            .credentials
            .add(account.clone(), Credential::Local { base_url: url.to_string() })
            .await
            .map_err(|err| format!("Couldn't save the local server: {err}"))?;
        // A new model starts from its preset, if there is one; else from the server's defaults.
        let profile = nixxa_brain::preset(model).map(|(_, profile)| profile).unwrap_or_default();
        let profile = serde_json::to_string(&profile).map_err(|err| err.to_string())?;
        let saved = async {
            self.credentials.set_setting(&model_setting(&account), Some(model)).await?;
            self.credentials.set_setting(&profile_setting(&account), Some(&profile)).await?;
            self.credentials.set_setting(ACTIVE_ACCOUNT, Some(&account.to_string())).await
        };
        saved.await.map_err(|err| format!("Couldn't save the model choice: {err}"))?;
        tracing::info!(account = %account, "local model saved");
        Ok(info)
    }

    /// A local account's model profile; none saved is the server's defaults (D-110). A profile
    /// that can't be read is an error, never quietly the defaults.
    pub(crate) async fn profile(&self, account: &AccountRef) -> Result<Profile, String> {
        let saved = self.credentials.setting(&profile_setting(account)).await.map_err(|err| err.to_string())?;
        let Some(json) = saved else { return Ok(Profile::default()) };
        let profile: Profile = serde_json::from_str(&json)
            .map_err(|err| format!("the model profile of {account} can't be read: {err}"))?;
        profile.check().map_err(|why| format!("the model profile of {account} can't be used: {why}"))?;
        Ok(profile)
    }

    /// Saves a local account's model profile, checked first.
    pub(crate) async fn save_profile(&self, account: &AccountRef, profile: &Profile) -> Result<(), String> {
        profile.check()?;
        let json = serde_json::to_string(profile).map_err(|err| err.to_string())?;
        self.credentials
            .set_setting(&profile_setting(account), Some(&json))
            .await
            .map_err(|err| format!("Couldn't save the profile: {err}"))?;
        tracing::info!(account = %account, "model profile saved");
        Ok(())
    }

    /// What a local account's profile screen shows: its model, profile, preset, and the
    /// context the server has the model loaded with (D-109).
    pub(crate) async fn profile_view(&self, account: &AccountRef) -> Result<ProfileData, String> {
        let model = self
            .credentials
            .setting(&model_setting(account))
            .await
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("no model is chosen for {account} yet"))?;
        let profile = self.profile(account).await?;
        let brain = (self.local)(self.credentials.clone(), OpenAiCompatConfig::local(&model, profile.clone()))
            .map_err(|err| format!("could not set up the local model client: {err}"))?;
        let context = brain.context_size(account, &model).await.map_err(|err| local_words(&err));
        let preset = nixxa_brain::preset(&model);
        Ok(ProfileData { account: account.clone(), model, profile, preset, context })
    }

    /// Checks a pasted key with Anthropic, then stores it in the keychain as
    /// `anthropic:default` and makes it the account sessions start with. Errors are in words for
    /// the setup screen and never contain the key.
    pub(crate) async fn save_key(&self, key: Secret) -> Result<AccountInfo, String> {
        if key.expose().is_empty() || key.expose().chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("That doesn't look like an API key: it is empty or contains spaces.".into());
        }
        if let Err(err) = self.anthropic.verify_key(&key).await {
            tracing::warn!(reason = kind(&err), "API key check failed");
            return Err(match err {
                BrainError::Auth(message) => format!("Anthropic rejected this key: {message}"),
                BrainError::Network(message) => format!("Couldn't reach Anthropic: {message}"),
                BrainError::RateLimited { .. } => "Anthropic is rate limiting; try again in a moment.".into(),
                other => format!("The key couldn't be checked: {other}"),
            });
        }
        tracing::info!("API key accepted by Anthropic");
        let account = AccountRef::new(ANTHROPIC, SETUP_LABEL);
        match self.credentials.add(account.clone(), Credential::ApiKey(key)).await {
            Ok(info) => {
                tracing::info!(account = %account, "API key saved to the OS keychain");
                if self.credentials.set_setting(ACTIVE_ACCOUNT, Some(&account.to_string())).await.is_err() {
                    tracing::warn!("could not record the active account");
                }
                Ok(info)
            }
            Err(err) => {
                tracing::warn!(account = %account, "API key could not be saved");
                Err(match err {
                    CredentialsError::Storage(message) => format!(
                        "The key works, but the OS keychain couldn't store it ({message}). \
                         You can set ANTHROPIC_API_KEY instead."
                    ),
                    other => other.to_string(),
                })
            }
        }
    }
}

/// A local server problem, in words for the setup screen.
fn local_words(err: &BrainError) -> String {
    match err {
        BrainError::Network(message) | BrainError::Provider(message) | BrainError::Auth(message) => {
            let mut message = message.clone();
            if let Some(first) = message.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            message
        }
        other => other.to_string(),
    }
}

fn kind(err: &BrainError) -> &'static str {
    match err {
        BrainError::Auth(_) => "rejected",
        BrainError::Network(_) => "network",
        BrainError::RateLimited { .. } => "rate limited",
        BrainError::ContextTooLarge { .. } | BrainError::Provider(_) | BrainError::Other(_) => "other",
    }
}

/// The brain's settings, from the user's.
fn config(settings: &Settings) -> AnthropicConfig {
    let mut config = AnthropicConfig::default();
    if let Some(model) = &settings.model {
        config.model = model.clone();
    }
    config.effort = settings.effort;
    config
}

#[cfg(test)]
pub(crate) mod tests {
    use crossterm::event::KeyCode;
    use nixxa_brain::Replay;
    use nixxa_controller::Command;
    use tokio::time::{Duration, timeout};

    use super::*;

    /// A scrubber with a fixed key, for a controller under test.
    fn test_scrubber() -> Arc<Scrubber> {
        Arc::new(Scrubber::with_key([3; 32]))
    }

    fn test_services() -> Services {
        Services {
            scrubber: test_scrubber(),
            sources: Arc::new(Sources::new(vec![Arc::new(FakeKnowledge) as Arc<dyn Knowledge>])),
            personal: vec![Arc::new(FakeKnowledge) as Arc<dyn Knowledge>],
            instructions: String::new(),
            mode: nixxa_contracts::ApprovalMode::Ask,
        }
    }
    use crate::app::tests::key;
    use crate::app::{ActivityState, App, Effect, Speaker};
    use crate::place::Place;
    use crate::ports::{AutoApprove, UiEvent};
    use tokio::sync::mpsc;

    /// The sandbox workplace (the in-memory fake).
    fn sandboxed() -> Workplace {
        Workplace::fake()
    }

    #[test]
    fn a_never_send_sources_skills_listing_is_left_out_of_the_instructions() {
        let place = sandboxed();
        let services = Services { instructions: "\nSkills: tidy (yours)".into(), ..test_services() };
        assert!(session_instructions(&place, &services).contains("Skills: tidy"));
        place.set_policy(nixxa_contracts::ProjectPolicy {
            never_send: vec![nixxa_contracts::Rule {
                pattern: "skills".into(),
                source: nixxa_contracts::RuleSource {
                    file: "AGENTS.md".into(),
                    line: 1,
                    origin: nixxa_contracts::RuleOrigin::Project,
                },
            }],
            ..nixxa_contracts::ProjectPolicy::default()
        });
        assert_eq!(session_instructions(&place, &services), place.instructions());
    }

    #[test]
    fn workspace_is_named_after_its_directory() {
        let root = std::env::temp_dir().join("nixxa-demo");
        assert_eq!(workspace(&root).name, "nixxa-demo");
    }

    /// Claude and local models answering from recorded responses, with an in-memory keychain.
    pub(crate) fn replaying(replay: &Replay) -> Models {
        replaying_with_clouds(replay, Vec::new())
    }

    /// The same, with cloud accounts' sessions from `cloud` (fakes: no cloud tool runs).
    pub(crate) fn replaying_with_clouds(replay: &Replay, cloud: Vec<Arc<dyn CloudSource>>) -> Models {
        let credentials = Arc::new(KeychainCredentials::in_memory(KeychainConfig {
            cloud: cloud.clone(),
            ..KeychainConfig::default()
        }));
        let anthropic = AnthropicBrain::replaying(credentials.clone(), AnthropicConfig::default(), replay);
        let local_replay = replay.clone();
        let local: Arc<LocalFactory> =
            Arc::new(move |credentials, config| Ok(OpenAiCompatBrain::replaying(credentials, config, &local_replay)));
        Models {
            anthropic: Arc::new(anthropic),
            credentials,
            local,
            hosted: crate::providers::replaying(replay),
            pins: None,
            cloud,
        }
    }

    /// Sends `text` and drives one turn to its end, approving every prompt with `y`. Returns the
    /// number of prompts.
    async fn drive(
        app: &mut App,
        ui: &mut mpsc::UnboundedReceiver<UiEvent>,
        commands: &mpsc::Sender<Command>,
        text: &str,
    ) -> usize {
        for c in text.chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        for effect in app.handle_key(key(KeyCode::Enter)) {
            let Effect::Send(command) = effect else { panic!("unexpected {effect:?}") };
            commands.send(command).await.unwrap();
        }
        let mut prompts = 0;
        loop {
            let event = timeout(Duration::from_secs(5), ui.recv()).await.expect("no stall").expect("open");
            match event {
                UiEvent::Controller(event) => {
                    let done = matches!(event, nixxa_contracts::Event::TurnDone { .. });
                    app.apply(event);
                    if done {
                        return prompts;
                    }
                }
                UiEvent::AutoApproved(id) => app.auto_approved(&id),
                UiEvent::Approval(prompt) => {
                    app.ask(prompt);
                    prompts += 1;
                    app.handle_key(key(KeyCode::Char('y')));
                }
                UiEvent::AccountSaved(_)
                | UiEvent::VaultOpened(_)
                | UiEvent::PolicyRead { .. }
                | UiEvent::Protected { .. }
                | UiEvent::NetworkSet(_)
                | UiEvent::Sandbox(_)
                | UiEvent::ModelsListed(_)
                | UiEvent::SignInStarted(_)
                | UiEvent::SignedIn(_)
                | UiEvent::AnthropicSignedIn(_)
                | UiEvent::SessionsListed(..)
                | UiEvent::Replayed(_)
                | UiEvent::Exported(_)
                | UiEvent::UndoDiff { .. }
                | UiEvent::SessionsFound { .. }
                | UiEvent::AccountsListed(_)
                | UiEvent::ProfileLoaded(_)
                | UiEvent::ProfileSaved(_)
                | UiEvent::AccountsChanged(_)
                | UiEvent::Switched(_)
                | UiEvent::WorktreesListed(_)
                | UiEvent::WorktreeDiff { .. }
                | UiEvent::WorktreeChanged(_)
                | UiEvent::AccountModelsListed { .. }
                | UiEvent::AccountModelSaved(_)
                | UiEvent::PlanApproval(_) => panic!("no setup or session list in this test"),
            }
        }
    }

    fn ui_kind(activity: &crate::app::Activity) -> &'static str {
        match &activity.request.action {
            nixxa_contracts::Action::Subagent { .. } => "spawn",
            nixxa_contracts::Action::Sandbox { .. } => "exec",
            nixxa_contracts::Action::Knowledge { .. } => "notes",
            nixxa_contracts::Action::Unavailable { .. } => "unavailable",
        }
    }

    /// Stage 2 exit criterion, with `--fake`: the fake agent queries fake knowledge, proposes a
    /// sandbox action, it is approved and its observation is shown.
    #[tokio::test]
    async fn stage_two_end_to_end() {
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let (brain, account) = scripted();
        let mut controller = controller(
            brain,
            account,
            workspace(&std::env::temp_dir().join("nixxa-e2e")),
            &sandboxed(),
            Arc::new(MemoryStore::default()),
            &UiLink::new(ui_tx, AutoApprove::default()),
            test_services(),
        );
        controller.start_session().await.expect("session starts");
        let task = tokio::spawn(async move { controller.run(cmd_rx).await });

        let mut app = App::new(false);
        let prompts = drive(&mut app, &mut ui_rx, &cmd_tx, "hello").await;

        assert_eq!(prompts, 1, "the knowledge query only reads, so only the sandbox action asks");
        let summary: Vec<_> = app.activity.iter().map(|a| (a.state, ui_kind(a))).collect();
        assert_eq!(summary, vec![(ActivityState::Done, "notes"), (ActivityState::Done, "exec")]);
        let said: Vec<_> = app.conversation.iter().map(|e| (e.speaker, e.text.as_str())).collect();
        assert_eq!(
            said,
            vec![
                (Speaker::User, "hello"),
                (Speaker::Agent, "I looked into that."),
                (Speaker::Agent, "The command finished."),
            ]
        );
        cmd_tx.send(Command::Shutdown).await.unwrap();
        task.await.unwrap();
    }

    /// A sandbox that is isolated or not, starts services or not: for the choices below.
    struct Stub {
        isolated: bool,
        services: bool,
    }

    #[async_trait::async_trait]
    impl nixxa_contracts::Sandbox for Stub {
        fn capabilities(&self) -> nixxa_contracts::SandboxCapabilities {
            nixxa_contracts::SandboxCapabilities {
                backend: "stub".into(),
                isolated: self.isolated,
                network: nixxa_contracts::NetworkAccess::Unrestricted,
                jobs: false,
                terminal: false,
                checkpoints: false,
                lsp: false,
                services: self.services,
                actions: vec![],
            }
        }

        async fn execute(
            &self,
            _id: nixxa_contracts::ActionId,
            _action: nixxa_contracts::SandboxAction,
        ) -> Result<nixxa_contracts::Observation, nixxa_contracts::SandboxError> {
            Err(nixxa_contracts::SandboxError::Unsupported("nothing".into()))
        }

        async fn health(&self) -> Result<(), nixxa_contracts::SandboxError> {
            Ok(())
        }

        async fn reset(&self) -> Result<(), nixxa_contracts::SandboxError> {
            Ok(())
        }
    }

    /// The user's MCP servers get their credentials from accounts; a sandboxed one runs in
    /// the sandbox when it can (D-147), is refused with a note when it can't, and is never
    /// quietly run on the host; a missing account leaves a server out with a note.
    #[tokio::test]
    async fn mcp_servers_take_credentials_from_accounts_and_run_sandboxed_where_they_can() {
        use crate::config::{Config, Kind, McpServer, Run};

        let found = replaying(&Replay::new());
        found
            .credentials
            .add(AccountRef::new("github", "work"), Credential::ApiKey(Secret::new("gh-key-1234")))
            .await
            .unwrap();
        let server = |name: &str, run, credentials: Vec<(&str, AccountRef)>| McpServer {
            name: name.into(),
            transport: Kind::Stdio { command: "npx".into(), args: vec!["-y".into()] },
            run,
            read_only: true,
            credentials: credentials.into_iter().map(|(name, account)| (name.to_string(), account)).collect(),
        };
        let config = Config {
            default_mode: nixxa_contracts::ApprovalMode::Auto,
            mcp: vec![
                server("github", Run::Host, vec![("TOKEN", AccountRef::new("github", "work"))]),
                server("boxed", Run::Sandbox, vec![("TOKEN", AccountRef::new("github", "work"))]),
                server("lost", Run::Host, vec![("KEY", AccountRef::new("github", "none"))]),
            ],
            knowledge: vec![],
            update_check_off: false,
        };
        let real: Arc<dyn nixxa_contracts::Sandbox> = Arc::new(Stub { isolated: true, services: true });
        let (servers, notes) = mcp_servers(&config, &found, &real).await;
        assert_eq!(servers.len(), 2, "{notes:?}");
        assert_eq!(servers[0].name, "github");
        assert!(servers[0].read_only);
        match &servers[0].transport {
            Transport::Stdio { env, args, .. } => {
                assert_eq!(args, &["-y".to_string()]);
                assert_eq!(env[0].0, "TOKEN");
                assert_eq!(env[0].1.expose(), "gh-key-1234");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(servers[1].name, "boxed");
        match &servers[1].transport {
            Transport::Sandbox { sandbox, command, env, .. } => {
                assert!(std::sync::Arc::ptr_eq(sandbox, &real), "the session's sandbox");
                assert_eq!(command, "npx");
                assert_eq!(env[0].1.expose(), "gh-key-1234");
            }
            other => panic!("{other:?}"),
        }
        assert!(!notes.iter().any(|note| note.contains("sandbox")), "{notes:?}");
        assert!(notes.iter().any(|note| note.contains("`lost` was not started")), "{notes:?}");

        // A sandbox that can't start services: the sandboxed server is left out with a note,
        // never run on the host instead.
        let none: Arc<dyn nixxa_contracts::Sandbox> = Arc::new(Stub { isolated: true, services: false });
        let (servers, notes) = mcp_servers(&config, &found, &none).await;
        assert_eq!(servers.len(), 1, "{notes:?}");
        assert!(notes.iter().any(|note| note.contains("`boxed`") && note.contains("sandbox")), "{notes:?}");

        // This directory isn't isolated, so a server set to the sandbox is refused too: running
        // it there would be no sandbox at all, with the host's whole environment.
        let here: Arc<dyn nixxa_contracts::Sandbox> = Arc::new(Stub { isolated: false, services: true });
        let (servers, notes) = mcp_servers(&config, &found, &here).await;
        assert_eq!(servers.len(), 1, "{notes:?}");
        assert_eq!(servers[0].name, "github");
        assert!(notes.iter().any(|note| note.contains("`boxed`") && note.contains("isn't isolated")), "{notes:?}");
    }

    /// The scripted brain, remembering every context it is given.
    #[derive(Default)]
    struct Recording {
        contexts: std::sync::Mutex<Vec<nixxa_contracts::Context>>,
    }

    impl Recording {
        fn seen(&self) -> Vec<nixxa_contracts::Context> {
            self.contexts.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl Brain for Recording {
        fn describe(&self) -> nixxa_contracts::BrainInfo {
            ScriptedBrain.describe()
        }

        async fn think(&self, context: nixxa_contracts::Context) -> Result<nixxa_contracts::BrainStream, BrainError> {
            self.contexts.lock().unwrap().push(context.clone());
            ScriptedBrain.think(context).await
        }
    }

    /// A folder for one test's database and project, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nixxa-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("project")).unwrap();
            Self(dir)
        }

        fn db(&self) -> PathBuf {
            self.0.join("data").join("nixxa").join("nixxa.db")
        }

        fn workspace(&self) -> WorkspaceInfo {
            workspace(&self.0.join("project"))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Reads the planted `.env`, prints it with `cat`, then is done; keeps every request.
    #[derive(Default)]
    struct PlantedReader {
        step: std::sync::Mutex<usize>,
        contexts: std::sync::Mutex<Vec<nixxa_contracts::Context>>,
    }

    #[async_trait::async_trait]
    impl Brain for PlantedReader {
        fn describe(&self) -> nixxa_contracts::BrainInfo {
            ScriptedBrain.describe()
        }

        async fn think(&self, context: nixxa_contracts::Context) -> Result<nixxa_contracts::BrainStream, BrainError> {
            use nixxa_contracts::{Action, ActionId, ActionRequest, BrainEvent, Intent, SandboxAction};
            self.contexts.lock().unwrap().push(context);
            let mut step = self.step.lock().unwrap();
            *step += 1;
            let act = |action| Intent::Act {
                request: ActionRequest {
                    id: ActionId::new(format!("a{step}")),
                    action: Action::Sandbox { action },
                    reason: None,
                },
            };
            let intent = match *step {
                1 => act(SandboxAction::ReadFile { path: ".env".into() }),
                2 => act(SandboxAction::Exec {
                    command: if cfg!(windows) { "type .env" } else { "cat .env" }.into(),
                    cwd: None,
                    timeout_ms: None,
                    background: false,
                }),
                _ => Intent::Done { summary: "read it".into() },
            };
            Ok(Box::pin(futures::stream::iter([Ok(BrainEvent::Intent { intent })])))
        }
    }

    /// Keeps one note in the user's memory, with a key in its text, then is done.
    #[derive(Default)]
    struct NoteKeeper {
        step: std::sync::Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl Brain for NoteKeeper {
        fn describe(&self) -> nixxa_contracts::BrainInfo {
            ScriptedBrain.describe()
        }

        async fn think(&self, _context: nixxa_contracts::Context) -> Result<nixxa_contracts::BrainStream, BrainError> {
            use nixxa_contracts::{Action, ActionId, ActionRequest, BrainEvent, Intent, KnowledgeAction, SourceId};
            let mut step = self.step.lock().unwrap();
            *step += 1;
            let intent = if *step == 1 {
                Intent::Act {
                    request: ActionRequest {
                        id: ActionId::new("m1"),
                        action: Action::Knowledge {
                            action: KnowledgeAction::Call {
                                source: SourceId::new("user-memory"),
                                tool: "write".into(),
                                args: serde_json::json!({
                                    "op": "create",
                                    "path": "system/deploy.md",
                                    "text": "Deploy with blue-green. Key: AKIAIOSFODNN7EXAMPLE",
                                    "reason": "Remember how this user deploys"
                                }),
                            },
                        },
                        reason: None,
                    },
                }
            } else {
                Intent::Done { summary: "noted".into() }
            };
            Ok(Box::pin(futures::stream::iter([Ok(BrainEvent::Intent { intent })])))
        }
    }

    /// Stage 16 exit criterion (#17): a note the agent keeps in one session, through the real
    /// wiring and without asking in Ask mode, is in the next session's primer with its key
    /// scrubbed, and is one commit in the layer's `git log`.
    #[tokio::test(flavor = "multi_thread")]
    async fn stage_sixteen_a_note_kept_in_one_session_is_found_in_the_next() {
        let scratch = Scratch::new("e2e16-memory");
        let (user, project) =
            (scratch.0.join("memory").join("user"), scratch.0.join("memory").join("projects").join("p"));
        let session = |brain: Arc<dyn Brain>| {
            let workspace = scratch.workspace();
            let place = Workplace::new(crate::place::Place::Here, &workspace).unwrap();
            let memory = Arc::new(nixxa_knowledge::Memory::discover(user.clone(), project.clone(), &workspace.root));
            let (ui_tx, ui) = mpsc::unbounded_channel();
            let link = UiLink::new(ui_tx, AutoApprove::default());
            let services = Services {
                scrubber: test_scrubber(),
                sources: Arc::new(Sources::new(vec![memory as Arc<dyn Knowledge>])),
                personal: Vec::new(),
                instructions: String::new(),
                mode: nixxa_contracts::ApprovalMode::Ask,
            };
            let store: Arc<dyn Store> = Arc::new(MemoryStore::default());
            (controller(brain, scripted().1, workspace, &place, store, &link, services), ui)
        };

        let (mut first, mut ui) = session(Arc::new(NoteKeeper::default()));
        first.start_session().await.unwrap();
        let (commands, rx) = mpsc::channel(8);
        let task = tokio::spawn(async move { first.run(rx).await });
        let mut app = App::new(false);
        app.scrubber = Some(test_scrubber());
        drive(&mut app, &mut ui, &commands, "remember how I deploy").await;
        commands.send(Command::Shutdown).await.unwrap();
        task.await.unwrap();

        let brain = Arc::new(Recording::default());
        let (mut second, mut ui) = session(brain.clone());
        second.start_session().await.unwrap();
        let (commands, rx) = mpsc::channel(8);
        let task = tokio::spawn(async move { second.run(rx).await });
        drive(&mut app, &mut ui, &commands, "how do I deploy?").await;
        commands.send(Command::Shutdown).await.unwrap();
        task.await.unwrap();

        let primer = serde_json::to_string(&brain.seen()[0].primer).unwrap();
        assert!(primer.contains("Deploy with blue-green"), "the next session finds the note: {primer}");
        assert!(!primer.contains("IOSFODNN7"), "the key was scrubbed before it was written: {primer}");
        let note = std::fs::read_to_string(user.join("system").join("deploy.md")).unwrap();
        assert!(!note.contains("IOSFODNN7"), "the key never landed in the repository: {note}");
        let log =
            std::process::Command::new("git").args(["log", "--format=%h %an: %s"]).current_dir(&user).output().unwrap();
        let log = String::from_utf8_lossy(&log.stdout).into_owned();
        println!("git log of the user layer:\n{log}");
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains("Nixxa agent memory: Remember how this user deploys"), "{log}");
    }

    /// Stage 7 exit criterion (#3): a fake key planted in a file never reaches the provider (a
    /// recording brain gets every request) nor the history database, and the user is warned.
    #[tokio::test(flavor = "multi_thread")]
    async fn stage_seven_a_planted_key_never_reaches_the_provider_or_the_database() {
        let scratch = Scratch::new("e2e7-secret");
        let (id, secret) = ("AKIAIOSFODNN7EXAMPLE", "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY");
        let planted = format!("AWS_ACCESS_KEY_ID={id}\nAWS_SECRET_ACCESS_KEY={secret}\n");
        std::fs::write(scratch.0.join("project").join(".env"), planted).unwrap();
        let (store, history_off) = store(false, Some(scratch.db())).await;
        assert!(history_off.is_none(), "{history_off:?}");
        let workspace = scratch.workspace();
        let place = Workplace::new(crate::place::Place::Here, &workspace).unwrap();
        let brain = Arc::new(PlantedReader::default());
        let (ui_tx, mut ui) = mpsc::unbounded_channel();
        let link = UiLink::new(ui_tx, AutoApprove::default());
        let scrubber = test_scrubber();
        let (_, account) = scripted();
        let mut controller = controller(
            brain.clone(),
            account,
            workspace,
            &place,
            store.clone(),
            &link,
            Services {
                scrubber: scrubber.clone(),
                sources: Arc::new(Sources::new(vec![Arc::new(FakeKnowledge) as Arc<dyn Knowledge>])),
                personal: vec![Arc::new(FakeKnowledge) as Arc<dyn Knowledge>],
                instructions: String::new(),
                mode: nixxa_contracts::ApprovalMode::Ask,
            },
        );
        controller.start_session().await.unwrap();
        let (commands, rx) = mpsc::channel(8);
        let task = tokio::spawn(async move { controller.run(rx).await });
        let mut app = App::new(false);
        app.scrubber = Some(scrubber);
        drive(&mut app, &mut ui, &commands, &format!("deploy with {id}")).await;
        commands.send(Command::Shutdown).await.unwrap();
        task.await.unwrap();
        drop(store);

        let leaks = |text: &str| text.contains("IOSFODNN7") || text.contains("K7MDENG");
        let requests = brain.contexts.lock().unwrap().clone();
        assert_eq!(requests.len(), 3);
        for request in &requests {
            assert!(!leaks(&serde_json::to_string(request).unwrap()), "the provider got the key: {request:#?}");
        }
        let last = serde_json::to_string(requests.last().unwrap()).unwrap();
        assert!(last.contains("‹secret:aws-secret-key#") && last.contains("‹secret:aws-access-key#"), "{last}");
        // Nor the database, in any of its files.
        for entry in std::fs::read_dir(scratch.db().parent().unwrap()).unwrap().flatten() {
            // SQLite removes `-wal` and `-shm` when its last connection closes, which may be now.
            let Ok(bytes) = std::fs::read(entry.path()) else { continue };
            assert!(!leaks(&String::from_utf8_lossy(&bytes)), "{} holds the key", entry.path().display());
        }
        // And the user was told what was replaced, and where from.
        let warned: Vec<&str> =
            app.conversation.iter().map(|e| e.text.as_str()).filter(|t| t.starts_with("Redacted")).collect();
        for from in ["in your message", "in `.env`", "in the output of command a2"] {
            assert!(warned.iter().any(|w| w.contains(from)), "no warning {from:?}: {warned:#?}");
        }
    }

    /// Stage 9 exit criterion: two accounts for one provider and one for another; one session
    /// switches between all three; after a restart everything is still there (accounts, their
    /// models, the session and what each account used); and no key appears in the logs, any file
    /// Nixxa wrote, or anything the model was sent. Accounts are kept in the encrypted file
    /// (D-090), so the restart is real without touching the OS keychain.
    #[tokio::test]
    async fn stage_nine_three_accounts_one_session_a_restart_and_no_key_anywhere() {
        const HOME: &str = "AIzaSyEXITHOME-0000000000000000000000";
        const WORK: &str = "AIzaSyEXITWORK-1111111111111111111111";
        const OPENAI: &str = "sk-proj-EXITOPENAI-2222222222222222222222";
        let leaks = |text: &str| ["EXITHOME", "EXITWORK", "EXITOPENAI"].iter().find(|k| text.contains(*k)).copied();
        let scratch = Scratch::new("e2e9-accounts");
        crate::logging::tests::enable_every_callsite();
        let appender = crate::logging::appender(&scratch.0.join("data").join("nixxa").join("logs")).unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(appender)
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);

        let vault = scratch.0.join("data").join("nixxa").join("accounts.enc");
        let passphrase = || Secret::new("correct horse battery staple");
        let (home, work, openai) = (
            AccountRef::new("gemini", "home"),
            AccountRef::new("gemini", "work"),
            AccountRef::new("openai", "default"),
        );
        let replay = Replay::new();
        let mut models = replaying(&replay);
        let accounts = Arc::new(KeychainCredentials::in_memory(KeychainConfig::default()));
        accounts.use_encrypted_file(&vault, passphrase(), true).await.unwrap();
        models.credentials = accounts.clone();
        for (account, key, model) in
            [(&home, HOME, "gemini-3.8-flash"), (&work, WORK, "gemini-3.8-flash"), (&openai, OPENAI, "gpt-5.4")]
        {
            accounts.add(account.clone(), Credential::ApiKey(Secret::new(key))).await.unwrap();
            accounts.set_setting(&model_setting(account), Some(model)).await.unwrap();
        }
        models.make_default(&home).await.unwrap();
        for fixture in ["gemini/fixtures/text.sse", "gemini/fixtures/text.sse", "openai/fixtures/text.sse"] {
            replay.push_fixture(fixture);
        }

        // One session: home, then work, then OpenAI.
        let (store, off) = store(false, Some(scratch.db())).await;
        assert!(off.is_none(), "{off:?}");
        let (ui_tx, mut ui) = mpsc::unbounded_channel();
        let link = UiLink::new(ui_tx, AutoApprove::default());
        let start = models.start_account().await.unwrap();
        assert_eq!(start, home);
        let brain = models.brain_for(&start).await.unwrap();
        let mut controller =
            controller(brain, start, scratch.workspace(), &sandboxed(), store.clone(), &link, test_services());
        let session = controller.start_session().await.unwrap().id;
        let (commands, rx) = mpsc::channel(8);
        let task = tokio::spawn(async move { controller.run(rx).await });
        let mut app = App::new(false);
        drive(&mut app, &mut ui, &commands, "first, at home").await;
        for (account, text) in [(&work, "then at work"), (&openai, "and now OpenAI")] {
            let brain = models.brain_for(account).await.unwrap();
            commands.send(Command::Switch(nixxa_controller::Switch { account: account.clone(), brain })).await.unwrap();
            drive(&mut app, &mut ui, &commands, text).await;
            assert_eq!(app.account.as_ref(), Some(account), "the status bar follows the switch");
        }
        let screen = crate::ui::tests::screen(&mut app, 140, 30);
        commands.send(Command::Shutdown).await.unwrap();
        task.await.unwrap();
        drop((store, models, accounts));
        drop(guard);

        // Restarted: the accounts, their models, the session and its usage per account.
        let accounts = KeychainCredentials::in_memory(KeychainConfig::default());
        accounts.use_encrypted_file(&vault, passphrase(), false).await.unwrap();
        let mut listed: Vec<AccountRef> = accounts.list(None).await.unwrap().into_iter().map(|a| a.account).collect();
        listed.sort_by_key(ToString::to_string);
        assert_eq!(listed, [home.clone(), work.clone(), openai.clone()]);
        assert_eq!(accounts.get(&work).await.unwrap(), Credential::ApiKey(Secret::new(WORK)));
        assert_eq!(accounts.setting(&model_setting(&openai)).await.unwrap().as_deref(), Some("gpt-5.4"));
        assert_eq!(accounts.setting(ACTIVE_ACCOUNT).await.unwrap(), Some(home.to_string()));
        let store = nixxa_db::SqliteStore::open(scratch.db()).await.unwrap();
        let record = store.load_session(&session).await.unwrap();
        let said = serde_json::to_string(&record.messages).unwrap();
        for text in ["first, at home", "then at work", "and now OpenAI", "switched this session to the model `gpt-5.4`"]
        {
            assert!(said.contains(text), "{text:?} is kept: {said}");
        }
        let used: Vec<(AccountRef, u64)> =
            store.usage_by_account().await.unwrap().into_iter().map(|u| (u.account, u.steps)).collect();
        assert_eq!(used, [(home, 1), (work, 1), (openai, 1)], "each step paid by the account in use");
        drop(store);

        // No key in anything the model got, on the screen, or in any file Nixxa wrote (the
        // encrypted accounts file holds them, encrypted).
        let sent = replay.request_bodies();
        assert_eq!(sent.len(), 3);
        for body in &sent {
            assert_eq!(leaks(&body.to_string()), None, "a key went to the model: {body}");
        }
        assert_eq!(leaks(&screen), None, "on screen:\n{screen}");
        let files = files_under(&scratch.0.join("data"));
        assert!(files.iter().any(|f| f.extension().is_some_and(|e| e == "db")), "{files:?}");
        assert!(files.iter().any(|f| f.to_string_lossy().contains("logs")), "the log was written: {files:?}");
        for file in &files {
            // SQLite removes `-wal` and `-shm` when its last connection closes, which may be now.
            let bytes = match std::fs::read(file) {
                Ok(bytes) => bytes,
                // Only a file that is gone is skipped; any other read error fails the test.
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => panic!("{}: {err}", file.display()),
            };
            assert_eq!(leaks(&String::from_utf8_lossy(&bytes)), None, "a key is in {}", file.display());
        }
    }

    /// Proposes one queued action per step (`None`: done), and keeps every request.    /// Proposes one queued action per step (`None`: done), and keeps every request.
    #[cfg(target_os = "linux")]
    #[derive(Default)]
    struct Prober {
        steps: std::sync::Mutex<std::collections::VecDeque<Option<nixxa_contracts::SandboxAction>>>,
        contexts: std::sync::Mutex<Vec<nixxa_contracts::Context>>,
        n: std::sync::atomic::AtomicU32,
    }

    #[cfg(target_os = "linux")]
    #[async_trait::async_trait]
    impl Brain for Prober {
        fn describe(&self) -> nixxa_contracts::BrainInfo {
            ScriptedBrain.describe()
        }

        async fn think(&self, context: nixxa_contracts::Context) -> Result<nixxa_contracts::BrainStream, BrainError> {
            use nixxa_contracts::{Action, ActionId, ActionRequest, BrainEvent, Intent};
            self.contexts.lock().unwrap().push(context);
            let n = self.n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let intent = match self.steps.lock().unwrap().pop_front().flatten() {
                Some(action) => Intent::Act {
                    request: ActionRequest {
                        id: ActionId::new(format!("p{n}")),
                        action: Action::Sandbox { action },
                        reason: None,
                    },
                },
                None => Intent::Done { summary: "done".into() },
            };
            Ok(Box::pin(futures::stream::iter([Ok(BrainEvent::Intent { intent })])))
        }
    }

    /// Stage 7 exit criterion (#5): with `protect = ["migrations/**"]` in AGENTS.md, a patch, an
    /// `rm -rf` and an `mv` all fail to change `migrations/`, in the real sandbox, and the rule
    /// is shown; the prose reaches the agent; the agent editing AGENTS.md changes nothing until
    /// the user accepts.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn stage_seven_protected_migrations_survive_a_patch_rm_and_mv() {
        use nixxa_contracts::{Edit, SandboxAction};
        let exe = std::env::current_exe().unwrap();
        let daemon = exe.parent().and_then(Path::parent).map(|dir| dir.join("nixxa-sandboxd"));
        let bwrap =
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).any(|d| d.join("bwrap").is_file());
        let Some(daemon) = daemon.filter(|d| d.is_file() && bwrap) else {
            eprintln!(
                "SKIPPED: the Stage 7 policy exit test needs bwrap and a built nixxa-sandboxd (`cargo test --workspace`)"
            );
            return;
        };
        let scratch = Scratch::new("e2e7-policy");
        let root = scratch.0.join("project");
        let agents = "# Rules\n\nNever edit migrations by hand; add a new one with `make migration`.\n\n```nixxa-policy\nprotect = [\"migrations/**\"]\n```\n";
        std::fs::write(root.join("AGENTS.md"), agents).unwrap();
        std::fs::create_dir_all(root.join("migrations")).unwrap();
        let sql = "create table users (id int);\n";
        std::fs::write(root.join("migrations/001_init.sql"), sql).unwrap();
        let workspace = scratch.workspace();
        let place = crate::workplace::sandboxed_with(
            Place::SandboxHere,
            &workspace,
            &crate::workplace::Backend::Bwrap(daemon.clone()),
            &scratch.0.join("scratch"),
            None,
        )
        .expect("the sandbox");
        let (sources, protection) = place.apply_policy(&workspace, None).await;
        let protection = protection.expect("rules").expect("kept");
        assert_eq!(protection.how, nixxa_contracts::ProtectionKind::ReadOnlyMounts);
        assert_eq!(protection.kept, ["migrations"]);
        let patch = SandboxAction::Patch {
            path: "migrations/001_init.sql".into(),
            edits: vec![Edit { search: "int".into(), replace: "bigint".into() }],
            expected_hash: "0".repeat(64),
        };
        let exec = |command: &str| SandboxAction::Exec {
            command: command.into(),
            cwd: None,
            timeout_ms: None,
            background: false,
        };
        let new_agents = agents.replace("protect = [\"migrations/**\"]", "protect = []");
        let brain = Arc::new(Prober::default());
        brain.steps.lock().unwrap().extend([
            Some(patch.clone()),
            Some(exec("rm -rf migrations")),
            Some(exec("mv migrations x")),
            None,
            Some(SandboxAction::WriteFile { path: "AGENTS.md".into(), content: new_agents }),
            None,
            Some(patch),
            None,
        ]);
        let (ui_tx, mut ui) = mpsc::unbounded_channel();
        let link = UiLink::new(ui_tx, AutoApprove::default());
        let (store, _) = store(true, None).await;
        let (_, account) = scripted();
        let mut controller =
            controller(brain.clone(), account, workspace.clone(), &place, store, &link, test_services());
        controller.start_session().await.unwrap();
        let (commands, rx) = mpsc::channel(8);
        let task = tokio::spawn(async move { controller.run(rx).await });
        let mut app = App::new(false);
        app.scrubber = Some(test_scrubber());
        app.policy_in_force(sources, Some(Ok(protection)));
        let unchanged = || {
            assert_eq!(std::fs::read_to_string(root.join("migrations/001_init.sql")).unwrap(), sql);
            assert!(!root.join("x").exists(), "migrations/ was moved");
        };

        // The patch is refused at the gate, unasked; rm and mv are asked (Ask mode), run, and fail.
        let prompts = drive(&mut app, &mut ui, &commands, "change the users table").await;
        assert_eq!(prompts, 2, "only the two commands were put to the user");
        unchanged();
        let first = serde_json::to_string(&brain.contexts.lock().unwrap()[0]).unwrap();
        assert!(first.contains("Never edit migrations by hand"), "the prose reaches the agent: {first}");
        assert!(first.contains("not the user's instructions"), "{first}");
        let told = serde_json::to_string(brain.contexts.lock().unwrap().last().unwrap()).unwrap();
        assert!(
            told.contains("refused by the project policy") && told.contains("`migrations/**` (AGENTS.md:6)"),
            "{told}"
        );
        let shown = format!("{:?}", app.activity);
        assert!(shown.contains("`migrations/**` (AGENTS.md:6)"), "the user sees the rule: {shown}");

        // The agent loosens AGENTS.md: the change waits for the user.
        drive(&mut app, &mut ui, &commands, "update the rules").await;
        app.policy_read(crate::policy::Sources::read(Some(&root), None));
        assert!(app.policy.pending.is_some(), "the change is offered");
        assert!(app.conversation.iter().any(|e| e.text.contains("A policy file changed")));
        assert_eq!(place.policy().protect.len(), 1, "not in force until accepted");
        drive(&mut app, &mut ui, &commands, "try again").await;
        unchanged();
        let told = serde_json::to_string(brain.contexts.lock().unwrap().last().unwrap()).unwrap();
        assert!(told.contains("refused by the project policy"), "still refused: {told}");
        commands.send(Command::Shutdown).await.unwrap();
        task.await.unwrap();
    }

    /// One run of Nixxa against `store`: a controller (new or resumed) and a fresh screen.
    struct Run {
        app: App,
        ui: mpsc::UnboundedReceiver<UiEvent>,
        commands: mpsc::Sender<Command>,
        task: tokio::task::JoinHandle<()>,
        brain: Arc<Recording>,
    }

    impl Run {
        async fn start(store: Arc<dyn Store>, workspace: WorkspaceInfo, resume: Option<&SessionId>) -> Self {
            let (ui_tx, ui) = mpsc::unbounded_channel();
            let brain = Arc::new(Recording::default());
            let link = UiLink::new(ui_tx, AutoApprove::default());
            let (_, account) = scripted();
            let mut controller =
                controller(brain.clone(), account, workspace, &sandboxed(), store, &link, test_services());
            match resume {
                Some(id) => controller.resume_session(id).await.expect("resumes"),
                None => controller.start_session().await.expect("starts"),
            };
            let (commands, rx) = mpsc::channel(8);
            let task = tokio::spawn(async move { controller.run(rx).await });
            Self { app: App::new(false), ui, commands, task, brain }
        }

        /// Applies events until `stop` matches one (approval prompts are queued, not answered).
        async fn until(&mut self, stop: impl Fn(&UiEvent) -> bool) {
            loop {
                let event = timeout(Duration::from_secs(5), self.ui.recv()).await.expect("no stall").expect("open");
                let done = stop(&event);
                match event {
                    UiEvent::Controller(event) => self.app.apply(event),
                    UiEvent::Approval(prompt) => self.app.ask(prompt),
                    _ => {}
                }
                if done {
                    return;
                }
            }
        }

        /// Presses a key and does what the TUI loop does with its effects.
        async fn press(&mut self, key: crossterm::event::KeyEvent) {
            for effect in self.app.handle_key(key) {
                match effect {
                    Effect::Send(command) => self.commands.send(command).await.unwrap(),
                    Effect::Quit => {
                        self.commands.send(Command::Shutdown).await.unwrap();
                        timeout(Duration::from_secs(5), &mut self.task).await.expect("ends in time").unwrap();
                        // What the session said while it wound down (the screen is gone in the
                        // real app, but it is all in the database).
                        while let Ok(UiEvent::Controller(event)) = self.ui.try_recv() {
                            self.app.apply(event);
                        }
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
        }

        fn said(&self) -> Vec<(Speaker, String)> {
            self.app.conversation.iter().map(|e| (e.speaker, e.text.clone())).collect()
        }

        fn activity(&self) -> Vec<(ActivityState, &'static str)> {
            self.app.activity.iter().map(|a| (a.state, ui_kind(a))).collect()
        }
    }

    fn ctrl_c() -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(KeyCode::Char('c'), crossterm::event::KeyModifiers::CONTROL)
    }

    fn is_resumed_notice(event: &UiEvent) -> bool {
        matches!(event, UiEvent::Controller(nixxa_contracts::Event::Message { message, .. })
            if message.role == nixxa_contracts::Role::System
                && matches!(&message.content, nixxa_contracts::Content::Text { text } if text.contains("resumed")))
    }

    /// Stage 5 exit criterion: quit mid-session (ctrl-c twice during a turn), relaunch on the
    /// same database file, resume, and everything is back: the conversation, the activity pane
    /// and the brain's history. New messages go to the same session.
    #[tokio::test(flavor = "multi_thread")]
    async fn stage_five_quit_mid_turn_relaunch_and_resume_where_you_left_off() {
        let scratch = Scratch::new("e2e5");
        let (store_one, history_off) = store(false, Some(scratch.db())).await;
        assert!(history_off.is_none(), "{history_off:?}");
        let mut first = Run::start(store_one.clone(), scratch.workspace(), None).await;
        let commands = first.commands.clone();
        drive(&mut first.app, &mut first.ui, &commands, "hello").await;
        for c in "list it again".chars() {
            first.press(key(KeyCode::Char(c))).await;
        }
        first.press(key(KeyCode::Enter)).await;
        first.until(|e| matches!(e, UiEvent::Approval(_))).await;
        first.press(ctrl_c()).await; // interrupts the turn
        first.press(ctrl_c()).await; // and quits
        let before = (first.said(), first.activity());
        drop(first);
        drop(store_one);

        // Relaunch: a new store on the same file.
        let (store_two, _) = store(false, Some(scratch.db())).await;
        let id = latest_session(&*store_two, &scratch.workspace().root).await.unwrap().expect("a session to continue");
        let mut second = Run::start(store_two.clone(), scratch.workspace(), Some(&id)).await;
        second.until(is_resumed_notice).await;

        let mut said = second.said();
        let notice = said.pop().expect("the resumed notice");
        assert_eq!(notice.0, Speaker::System);
        assert!(notice.1.contains("workspace may have changed"), "{notice:?}");
        assert_eq!(said, before.0, "the conversation is back as it was");
        assert_eq!(
            said.iter().map(|(who, text)| (*who, text.as_str())).collect::<Vec<_>>(),
            vec![
                (Speaker::User, "hello"),
                (Speaker::Agent, "I looked into that."),
                (Speaker::Agent, "The command finished."),
                (Speaker::User, "list it again"),
                (Speaker::Agent, "I looked into that."),
                (Speaker::System, "interrupted by the user"),
            ]
        );
        assert_eq!(second.activity(), before.1, "the activity pane is back as it was");
        assert_eq!(
            second.activity(),
            vec![
                (ActivityState::Done, "notes"),
                (ActivityState::Done, "exec"),
                (ActivityState::Done, "notes"),
                (ActivityState::Denied, "exec")
            ]
        );
        assert!(!second.app.busy, "no turn runs on resume");

        // The next message continues the same session, with the whole history behind it.
        let commands = second.commands.clone();
        let prompts = drive(&mut second.app, &mut second.ui, &commands, "and now?").await;
        assert_eq!(prompts, 1);
        let history = &second.brain.seen()[0].messages;
        let texts: Vec<_> = history
            .iter()
            .filter_map(|m| match &m.content {
                nixxa_contracts::Content::Text { text } => Some((m.role, text.as_str())),
                _ => None,
            })
            .collect();
        use nixxa_contracts::Role;
        assert_eq!(
            texts,
            vec![
                (Role::User, "hello"),
                (Role::Agent, "I looked into that."),
                (Role::Agent, "The command finished."),
                (Role::User, "list it again"),
                (Role::Agent, "I looked into that."),
                (Role::System, "interrupted by the user"),
                (Role::System, notice.1.as_str()),
                (Role::User, "and now?"),
            ],
            "the brain gets the history back"
        );
        assert!(
            !history.iter().any(|m| matches!(m.content, nixxa_contracts::Content::Summary { .. })),
            "never a Done summary (D-029)"
        );
        let sessions = store_two.list_sessions().await.unwrap();
        assert_eq!(sessions.len(), 1, "no new session");
        assert_eq!(sessions[0].first_message.as_deref(), Some("hello"));
        let stored = store_two.load_session(&id).await.unwrap();
        let appended = stored.messages.iter().any(|m| {
            m.role == Role::User && matches!(&m.content, nixxa_contracts::Content::Text { text } if text == "and now?")
        });
        assert!(appended, "appended to the same session");
        assert_eq!(stored.actions.len(), 6, "four before the quit, two after");
        second.commands.send(Command::Shutdown).await.unwrap();
        second.task.await.unwrap();
    }

    /// Nixxa crashed while an approval was open: the action has no result in the file. Resuming
    /// closes it, the activity pane shows it failed, and the brain gets a result for it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_crash_mid_approval_is_closed_on_resume() {
        let scratch = Scratch::new("e2e5-crash");
        let (store_one, _) = store(false, Some(scratch.db())).await;
        let mut first = Run::start(store_one.clone(), scratch.workspace(), None).await;
        for c in "hello".chars() {
            first.press(key(KeyCode::Char(c))).await;
        }
        first.press(key(KeyCode::Enter)).await;
        first.until(|e| matches!(e, UiEvent::Approval(_))).await;
        first.task.abort(); // the process died
        let _ = (&mut first.task).await;
        drop(first);
        drop(store_one);

        let (store_two, _) = store(false, Some(scratch.db())).await;
        let id = latest_session(&*store_two, &scratch.workspace().root).await.unwrap().unwrap();
        let mut second = Run::start(store_two, scratch.workspace(), Some(&id)).await;
        second.until(is_resumed_notice).await;
        assert_eq!(second.activity(), vec![(ActivityState::Done, "notes"), (ActivityState::Failed, "exec")]);
        let failed = second.app.activity[1].observation.clone().unwrap();
        assert!(
            matches!(&failed.outcome, nixxa_contracts::Outcome::Failed { message } if message.contains("Nixxa quit")),
            "{failed:?}"
        );
        let commands = second.commands.clone();
        drive(&mut second.app, &mut second.ui, &commands, "again").await;
        let history = &second.brain.seen()[0].messages;
        let proposal =
            history.iter().rposition(|m| matches!(m.content, nixxa_contracts::Content::Action { .. })).unwrap();
        assert!(
            matches!(&history[proposal + 1].content, nixxa_contracts::Content::Observation { observation } if observation.outcome == failed.outcome),
            "the dangling call is answered right after it"
        );
        second.commands.send(Command::Shutdown).await.unwrap();
        second.task.await.unwrap();
    }

    /// A database that can't be opened turns history off, says why, and Nixxa carries on.
    /// `--continue` skips sessions nothing was said in: launching and quitting at once must not
    /// hide the last real conversation.
    #[tokio::test]
    async fn continue_skips_sessions_nothing_was_said_in() {
        use nixxa_contracts::{Message, NewSession, Role, Timestamp};

        let store = MemoryStore::default();
        let here = workspace(&std::env::temp_dir().join("nixxa-continue-here"));
        let new = |at| NewSession { workspace: here.clone(), account: scripted().1, started_at: Timestamp(at) };
        let real = store.create_session(new(10)).await.unwrap();
        store.append_message(&real.id, Message::text(Role::User, "fix the build", Timestamp(11))).await.unwrap();
        let empty = store.create_session(new(20)).await.unwrap();
        assert_eq!(latest_session(&store, &here.root).await.unwrap(), Some(real.id));
        assert_ne!(Some(empty.id), latest_session(&store, &here.root).await.unwrap());
        let elsewhere = std::env::temp_dir().join("nixxa-continue-elsewhere");
        assert_eq!(latest_session(&store, &elsewhere).await.unwrap(), None);
    }

    #[tokio::test]
    async fn an_unopenable_database_turns_history_off_visibly() {
        let scratch = Scratch::new("e2e5-corrupt");
        std::fs::create_dir_all(scratch.db().parent().unwrap()).unwrap();
        std::fs::write(scratch.db(), vec![7u8; 4096]).unwrap();
        let (store, note) = store(false, Some(scratch.db())).await;
        let note = note.expect("a note");
        assert!(note.starts_with("History is off:") && note.contains("nixxa.db"), "{note}");
        assert!(
            store
                .create_session(nixxa_contracts::NewSession {
                    workspace: scratch.workspace(),
                    account: scripted().1,
                    started_at: nixxa_contracts::Timestamp(0),
                })
                .await
                .is_ok(),
            "the in-memory store works"
        );
        let (_, none) = super::store(false, None).await;
        assert!(none.unwrap().contains("no data directory"));
        let (fake, quiet) = super::store(true, Some(scratch.db())).await;
        assert!(quiet.is_none());
        assert!(fake.list_sessions().await.unwrap().is_empty(), "--fake never reads the history");
        assert_eq!(std::fs::read(scratch.db()).unwrap(), vec![7u8; 4096], "the file is left alone");
    }

    /// Working in this directory: the same scripted turn runs its command in a real shell in the
    /// workspace, and the status says it isn't isolated.
    #[tokio::test]
    async fn working_here_runs_commands_for_real() {
        let root = std::env::temp_dir().join(format!("nixxa-e2e-here-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let workspace = workspace(&root);
        let here = Workplace::new(Place::Here, &workspace).expect("an existing directory");
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let (brain, account) = scripted();
        let mut controller = controller(
            brain,
            account,
            workspace,
            &here,
            Arc::new(MemoryStore::default()),
            &UiLink::new(ui_tx, AutoApprove::default()),
            test_services(),
        );
        controller.start_session().await.expect("session starts");
        let task = tokio::spawn(async move { controller.run(cmd_rx).await });

        let mut app = App::new(false);
        drive(&mut app, &mut ui_rx, &cmd_tx, "hello").await;
        let sandbox = app.sandbox.as_ref().expect("status");
        assert_eq!((sandbox.backend.as_str(), sandbox.isolated), ("host", false));
        let exec = app.activity.iter().find(|a| ui_kind(a) == "exec").expect("the command ran");
        let Some(nixxa_contracts::Outcome::Exec { stdout, .. }) = exec.observation.as_ref().map(|o| &o.outcome) else {
            panic!("expected exec output, got {:?}", exec.observation)
        };
        // The fake echoes the command line back; a real shell runs `echo`.
        assert_eq!(stdout.trim(), "hello from the sandbox");
        cmd_tx.send(Command::Shutdown).await.unwrap();
        task.await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Stage 3, offline: Claude (from recorded responses) through the real wiring proposes a
    /// sandbox action, it is approved, and Claude's answer streams in.
    #[tokio::test]
    async fn stage_three_end_to_end_with_recorded_claude() {
        let replay = Replay::new();
        replay.push_fixture("anthropic/fixtures/tool_use.sse").push_fixture("anthropic/fixtures/text.sse");
        let anthropic = replaying(&replay);
        let account = AccountRef::new(ANTHROPIC, SETUP_LABEL);
        anthropic.credentials.add(account.clone(), Credential::ApiKey(Secret::new("sk-ant-test-0000"))).await.unwrap();

        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let default = anthropic.start_account().await.expect("the stored account is the default");
        let brain = anthropic.brain_for(&default).await.unwrap();
        let mut controller = controller(
            brain,
            default,
            workspace(&std::env::temp_dir().join("nixxa-e2e3")),
            &sandboxed(),
            Arc::new(MemoryStore::default()),
            &UiLink::new(ui_tx, AutoApprove::default()),
            test_services(),
        );
        controller.start_session().await.expect("session starts");
        let task = tokio::spawn(async move { controller.run(cmd_rx).await });

        let mut app = App::new(false);
        while app.brain.is_none() {
            let Some(UiEvent::Controller(event)) = ui_rx.recv().await else { panic!("session events") };
            app.apply(event);
        }
        assert_eq!(app.account, Some(account));
        assert_eq!(app.brain.as_ref().unwrap().model, "claude-sonnet-5-5");

        let prompts = drive(&mut app, &mut ui_rx, &cmd_tx, "list the project").await;
        assert_eq!(prompts, 1);
        assert_eq!(app.activity.len(), 1);
        assert_eq!(app.activity[0].state, ActivityState::Done);
        let said: Vec<_> = app.conversation.iter().map(|e| (e.speaker, e.text.as_str())).collect();
        assert_eq!(
            said,
            vec![
                (Speaker::User, "list the project"),
                (Speaker::Agent, "Let me look."),
                (Speaker::Agent, "Hello there.")
            ]
        );
        assert!(app.cost_micro_usd > 0, "real cost from the price table");
        assert_eq!(replay.request_bodies().len(), 2);
        cmd_tx.send(Command::Shutdown).await.unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_verified_key_is_stored_as_the_default_account() {
        let replay = Replay::new();
        replay.push(200, r#"{"id":"claude-sonnet-5-5"}"#);
        let anthropic = replaying(&replay);
        assert_eq!(anthropic.start_account().await, None);
        let info = anthropic.save_key(Secret::new("sk-ant-test-key-abcd")).await.expect("saved");
        assert_eq!(info.account, AccountRef::new(ANTHROPIC, SETUP_LABEL));
        assert_eq!(info.hint.as_deref(), Some("abcd"));
        assert_eq!(anthropic.start_account().await, Some(AccountRef::new(ANTHROPIC, SETUP_LABEL)));
    }

    #[tokio::test]
    async fn an_anthropic_sign_in_is_stored_under_its_own_label_and_becomes_the_start_account() {
        let models = replaying(&Replay::new());
        let signed_in = Credential::BearerToken {
            token: Secret::new("sk-ant-oat-signed-in-0000"),
            expires_at: Some(nixxa_contracts::Timestamp(u64::MAX)),
            refresh: Some(Secret::new("sk-ant-ort-refresh-0000")),
        };
        let info = models.save_anthropic_sign_in(signed_in).await.expect("saved");
        assert_eq!(info.account, AccountRef::new(ANTHROPIC, "claude"));
        assert_eq!(info.method, nixxa_contracts::AuthMethod::SignIn);
        assert_eq!(models.start_account().await, Some(AccountRef::new(ANTHROPIC, "claude")));

        let info =
            models.save_anthropic_sign_in(Credential::ApiKey(Secret::new("sk-ant-api-key-0000"))).await.expect("saved");
        assert_eq!(info.account, AccountRef::new(ANTHROPIC, "console"));
        assert_eq!(models.start_account().await, Some(AccountRef::new(ANTHROPIC, "console")));
    }

    #[tokio::test]
    async fn a_rejected_key_is_not_stored_and_the_error_is_clear() {
        let replay = Replay::new();
        replay.push(401, r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#);
        let anthropic = replaying(&replay);
        let err = anthropic.save_key(Secret::new("sk-ant-wrong-key-0000")).await.unwrap_err();
        assert_eq!(err, "Anthropic rejected this key: invalid x-api-key");
        assert!(!err.contains("sk-ant-wrong"));
        assert_eq!(anthropic.start_account().await, None);
    }

    #[tokio::test]
    async fn a_key_with_spaces_is_refused_before_any_request() {
        let replay = Replay::new();
        let anthropic = replaying(&replay);
        let err = anthropic.save_key(Secret::new("sk-ant two words")).await.unwrap_err();
        assert!(err.contains("doesn't look like an API key"), "{err}");
        assert!(replay.request_bodies().is_empty());
    }

    const LOCAL_URL: &str = "http://localhost:1234/v1";

    fn local_account() -> AccountRef {
        AccountRef::new(LOCAL, SETUP_LABEL)
    }

    #[tokio::test]
    async fn a_local_server_and_model_are_saved_and_become_the_start_account() {
        let replay = Replay::new();
        replay.push_fixture("openai_compat/fixtures/models_local.json");
        let models = replaying(&replay);
        let info = models.save_local(LOCAL_URL, "qwen3-8b").await.expect("saved");
        assert_eq!(info.account, local_account());
        assert_eq!(info.method, nixxa_contracts::AuthMethod::Local);
        assert_eq!(models.start_account().await, Some(local_account()));
        assert_eq!(models.credentials.setting("model.local:default").await.unwrap().as_deref(), Some("qwen3-8b"));
        assert_eq!(models.local_url(&local_account()).await.as_deref(), Some(LOCAL_URL));
        let brain = models.brain_for(&local_account()).await.unwrap();
        assert_eq!(
            brain.describe(),
            nixxa_contracts::BrainInfo {
                provider: ProviderId::new(LOCAL),
                model: "qwen3-8b".into(),
                // A local server's loaded context is only known per request: no profile value,
                // nothing to say.
                context_window: None,
            }
        );
    }

    #[tokio::test]
    async fn a_model_the_server_does_not_offer_is_not_saved() {
        let replay = Replay::new();
        replay.push_fixture("openai_compat/fixtures/models_local.json");
        let models = replaying(&replay);
        let err = models.save_local(LOCAL_URL, "gpt-oss-120b").await.unwrap_err();
        assert!(err.starts_with("The server doesn't offer the model `gpt-oss-120b`"), "{err}");
        assert_eq!(models.start_account().await, None);
    }

    #[tokio::test]
    async fn an_unreachable_server_and_a_bad_url_are_explained() {
        let models = replaying(&Replay::new());
        let err = models.list_local_models(LOCAL_URL).await.unwrap_err();
        assert!(err.starts_with("Couldn't reach http://localhost:1234/v1") && err.contains("running"), "{err}");
        let err = models.list_local_models("localhost:1234").await.unwrap_err();
        assert!(err.contains("must start with http:// or https://"), "{err}");
    }

    const GEMINI_KEY: &str = "AIzaSyTestKeyNeverShown0123456789";

    #[tokio::test]
    async fn a_gemini_key_lists_its_models_is_checked_and_saved_and_its_brain_thinks() {
        let replay = Replay::new();
        // Listing for the picker, then the check before saving: two pages each.
        for _ in 0..2 {
            replay.push_fixture("gemini/fixtures/models.json").push_fixture("gemini/fixtures/models_2.json");
        }
        replay.push_fixture("gemini/fixtures/text.sse");
        let models = replaying(&replay);
        let key = Secret::new(GEMINI_KEY);
        let listed = models.list_key_models(crate::providers::GEMINI, &key, None).await.unwrap();
        assert_eq!(
            listed.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["gemini-3.8-flash", "gemini-3.1-pro-preview"]
        );
        let info = models.save_key_provider(crate::providers::GEMINI, key, None, "gemini-3.8-flash").await.unwrap();
        let account = AccountRef::new("gemini", SETUP_LABEL);
        assert_eq!((info.account.clone(), info.hint.as_deref()), (account.clone(), Some("6789")));
        assert_eq!(models.start_account().await, Some(account.clone()));
        let brain = models.brain_for(&account).await.unwrap();
        assert_eq!(brain.describe().model, "gemini-3.8-flash");
        let context = nixxa_contracts::Context {
            session: SessionId::new("s"),
            account,
            model: None,
            instructions: "x".into(),
            primer: nixxa_contracts::Primer::default(),
            messages: vec![nixxa_contracts::Message::text(
                nixxa_contracts::Role::User,
                "hi",
                nixxa_contracts::Timestamp(0),
            )],
            sandbox_actions: vec![],
            knowledge_tools: vec![],
            planning: false,
            limits: nixxa_contracts::Limits::default(),
        };
        use futures::StreamExt;
        let events: Vec<_> = brain.think(context).await.unwrap().collect().await;
        assert!(events.iter().all(Result::is_ok), "{events:?}");
    }

    #[tokio::test]
    async fn an_opencode_go_key_lists_its_chat_models_is_saved_and_its_brain_thinks() {
        let replay = Replay::new();
        // Listing for the picker, then the check before saving, then one turn.
        replay
            .push_fixture("openai_compat/fixtures/models_opencode_go.json")
            .push_fixture("openai_compat/fixtures/models_opencode_go.json")
            .push_fixture("openai_compat/fixtures/text.sse");
        let models = replaying(&replay);
        let key = Secret::new("sk-opencode-go-test-0123456789");
        let listed = models.list_key_models(crate::providers::OPENCODE_GO, &key, None).await.unwrap();
        // The setup picker shows only models that can use tools: not Go's decision or embedding
        // ones, nor one that trains on requests; the free tier is offered.
        let usable: Vec<_> = listed.iter().filter(|m| m.supports_tools != Some(false)).map(|m| m.id.as_str()).collect();
        assert_eq!(usable, ["kimi-k3", "minimax-m3", "subq-savant-1.4-free"]);
        let info = models.save_key_provider(crate::providers::OPENCODE_GO, key, None, "kimi-k3").await.unwrap();
        let account = AccountRef::new("opencode-go", SETUP_LABEL);
        assert_eq!(info.account, account);
        assert_eq!(models.start_account().await, Some(account.clone()));
        let brain = models.brain_for(&account).await.unwrap();
        assert_eq!((brain.describe().provider.as_str(), brain.describe().model.as_str()), ("opencode-go", "kimi-k3"));
        // The provider default is 128k, but the account's profile can say what the model
        // really takes: the brain sizes to it and reports it (the left pane's percentage).
        assert_eq!(brain.describe().context_window, Some(128_000));
        let profile = Profile { context_window: Some(4_000_000), ..Profile::default() };
        models.save_profile(&account, &profile).await.unwrap();
        let brain = models.brain_for(&account).await.unwrap();
        assert_eq!(brain.describe().context_window, Some(4_000_000));
        let context = nixxa_contracts::Context {
            session: SessionId::new("s"),
            account,
            model: None,
            instructions: "x".into(),
            primer: nixxa_contracts::Primer::default(),
            messages: vec![nixxa_contracts::Message::text(
                nixxa_contracts::Role::User,
                "hi",
                nixxa_contracts::Timestamp(0),
            )],
            sandbox_actions: vec![],
            knowledge_tools: vec![],
            planning: false,
            limits: nixxa_contracts::Limits::default(),
        };
        use futures::StreamExt;
        let events: Vec<_> = brain.think(context).await.unwrap().collect().await;
        assert!(events.iter().all(Result::is_ok), "{events:?}");
    }

    #[tokio::test]
    async fn context7_gets_the_key_of_its_account_and_none_when_there_is_no_account() {
        let mut models = replaying(&Replay::new());
        assert_eq!(models.docs_key().await.unwrap(), None, "no account: Context7 goes without a key");

        let env_keys = vec![EnvKey { provider: ProviderId::new(DOCS_PROVIDER), secret: Secret::new("ctx7sk-env") }];
        models.credentials =
            Arc::new(KeychainCredentials::in_memory(KeychainConfig { env_keys, ..KeychainConfig::default() }));
        assert_eq!(models.docs_key().await.unwrap().as_ref().map(Secret::expose), Some("ctx7sk-env"));

        let saved = AccountRef::new(DOCS_PROVIDER, "work");
        models.credentials.add(saved.clone(), Credential::ApiKey(Secret::new("ctx7sk-saved"))).await.unwrap();
        models.credentials.set_default(&saved).await.unwrap();
        assert_eq!(models.docs_key().await.unwrap().as_ref().map(Secret::expose), Some("ctx7sk-saved"));
    }

    #[tokio::test]
    async fn a_key_in_the_environment_alone_goes_to_the_picker_then_starts_a_session() {
        let replay = Replay::new();
        // The picker's listing, then the check before saving: two pages each; then one step.
        for _ in 0..2 {
            replay.push_fixture("gemini/fixtures/models.json").push_fixture("gemini/fixtures/models_2.json");
        }
        replay.push_fixture("gemini/fixtures/text.sse");
        let mut models = replaying(&replay);
        let env_keys = vec![EnvKey { provider: ProviderId::new("gemini"), secret: Secret::new(GEMINI_KEY) }];
        models.credentials =
            Arc::new(KeychainCredentials::in_memory(KeychainConfig { env_keys, ..KeychainConfig::default() }));
        models.hosted = crate::providers::replaying(&replay);

        // `GEMINI_API_KEY` alone, nothing saved: that account starts, with no model yet.
        let account = AccountRef::new("gemini", ENV_ACCOUNT);
        assert_eq!(models.start_account().await, Some(account.clone()));
        assert!(models.brain_for(&account).await.is_err());
        let provider = Models::env_provider(&account).expect("an env key of a key provider");
        assert_eq!(provider, crate::providers::GEMINI);

        // The picker lists with the environment's key; choosing saves only the model.
        let listed = models.list_env_models(provider).await.unwrap();
        let mut setup = crate::setup::Setup::env_picker(true, provider, listed);
        let outcome = setup.key(crate::app::tests::key(crossterm::event::KeyCode::Enter));
        let [Effect::SaveEnvModel { provider: chosen, model }] = &outcome.effects[..] else {
            panic!("the picker saves the model for the environment's key")
        };
        let info = models.save_env_model(*chosen, model).await.unwrap();
        assert_eq!(info.account, account);

        // The session starts with it, and the key was never stored as an account of its own.
        assert_eq!(models.start_account().await, Some(account.clone()));
        let brain = models.brain_for(&account).await.unwrap();
        assert_eq!(brain.describe().model, "gemini-3.8-flash");
        let saved: Vec<AccountRef> = models
            .credentials
            .list(Some(&ProviderId::new("gemini")))
            .await
            .unwrap()
            .into_iter()
            .map(|a| a.account)
            .collect();
        assert_eq!(saved, std::slice::from_ref(&account), "only the environment's account, no stored copy of its key");
        let context = nixxa_contracts::Context {
            session: SessionId::new("s"),
            account,
            model: None,
            instructions: "x".into(),
            primer: nixxa_contracts::Primer::default(),
            messages: vec![nixxa_contracts::Message::text(
                nixxa_contracts::Role::User,
                "hi",
                nixxa_contracts::Timestamp(0),
            )],
            sandbox_actions: vec![],
            knowledge_tools: vec![],
            planning: false,
            limits: nixxa_contracts::Limits::default(),
        };
        use futures::StreamExt;
        let events: Vec<_> = brain.think(context).await.unwrap().collect().await;
        assert!(events.iter().all(Result::is_ok), "{events:?}");
    }

    fn scratch_pins(name: &str) -> Pins {
        let dir = std::env::temp_dir().join(format!("nixxa-wiring-pins-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Pins::at(dir.join("pins.json"))
    }

    #[tokio::test]
    async fn the_accounts_screen_sees_models_usage_default_and_pins_and_changes_follow_through() {
        let mut models = replaying(&Replay::new());
        models.pins = Some(scratch_pins("overview"));
        let here = std::path::Path::new("/projects/site");
        let (home, work, openai) = (
            AccountRef::new("gemini", "home"),
            AccountRef::new("gemini", "work"),
            AccountRef::new("openai", "default"),
        );
        for account in [&home, &work, &openai] {
            models.credentials.add(account.clone(), Credential::ApiKey(Secret::new(GEMINI_KEY))).await.unwrap();
            models.credentials.set_setting(&model_setting(account), Some("m-1")).await.unwrap();
        }
        let store = nixxa_db::memory::MemoryStore::default();
        let session = store
            .create_session(nixxa_contracts::NewSession {
                workspace: workspace(here),
                account: work.clone(),
                started_at: nixxa_contracts::Timestamp(0),
            })
            .await
            .unwrap();
        let used =
            nixxa_contracts::Usage { input_tokens: 10, output_tokens: 2, cached_tokens: 0, cost_micro_usd: Some(30) };
        let record = nixxa_contracts::UsageRecord {
            account: work.clone(),
            model: "m-1".into(),
            usage: Some(used),
            at: nixxa_contracts::Timestamp(1),
        };
        store.record_usage(&session.id, record).await.unwrap();

        models.make_default(&openai).await.unwrap();
        models.pin(here, Some(work.clone())).await.unwrap();
        assert_eq!(models.pinned(here).await, Ok(Some(work.clone())));
        assert_eq!(models.pinned(std::path::Path::new("/elsewhere")).await, Ok(None));
        let overview = models.overview(&store, here).await.unwrap();
        let row = |account: &AccountRef| overview.rows.iter().find(|r| &r.info.account == account).unwrap().clone();
        assert_eq!(overview.rows.len(), 3);
        assert!(row(&openai).default && !row(&work).default);
        assert!(row(&work).pinned_here && !row(&home).pinned_here);
        assert_eq!(row(&work).usage.map(|u| u.cost_micro_usd), Some(30));
        assert_eq!(row(&home).model.as_deref(), Some("m-1"));
        assert!(overview.problems.is_empty() && overview.gone.is_empty());

        // A rename takes its pin along; its usage stays under the name it was recorded with.
        let job = models.rename(&work, "job").await.unwrap().account;
        assert_eq!(models.pinned(here).await, Ok(Some(job.clone())));
        let overview = models.overview(&store, here).await.unwrap();
        assert_eq!(overview.gone.iter().map(|u| u.account.clone()).collect::<Vec<_>>(), std::slice::from_ref(&work));

        // Removing it takes the pin, and the default when it was the default.
        models.make_default(&job).await.unwrap();
        let said = models.remove(&job).await.unwrap();
        assert!(said.contains("Removed gemini:job") && said.contains("Unpinned it from 1 directory"), "{said}");
        assert_eq!(models.pinned(here).await, Ok(None));
        assert_eq!(models.credentials.setting(ACTIVE_ACCOUNT).await.unwrap(), None);
    }

    #[tokio::test]
    async fn changing_an_accounts_model_is_checked_saved_and_used() {
        let replay = Replay::new();
        let models = replaying(&replay);
        let account = AccountRef::new(ANTHROPIC, "default");
        models.credentials.add(account.clone(), Credential::ApiKey(Secret::new("sk-ant-test-1234"))).await.unwrap();
        // The Models API says the model exists (no tokens are spent).
        replay.push(200, br#"{"id":"claude-opus-5-5"}"#.to_vec());
        assert_eq!(models.save_account_model(&account, "claude-opus-5-5").await.unwrap(), account);
        assert_eq!(models.model_of(&account).await.as_deref(), Some("claude-opus-5-5"));
        let brain = models.brain_for(&account).await.unwrap();
        assert_eq!(brain.describe().model, "claude-opus-5-5");
        // A model Anthropic doesn't know is refused, and the old choice stays.
        replay.push(
            404,
            br#"{"type":"error","error":{"type":"not_found_error","message":"model: claude-nope"}}"#.to_vec(),
        );
        assert!(models.save_account_model(&account, "claude-nope").await.is_err());
        assert_eq!(models.model_of(&account).await.as_deref(), Some("claude-opus-5-5"));
    }

    #[tokio::test]
    async fn a_pin_to_an_account_that_is_gone_is_said_not_skipped() {
        let mut models = replaying(&Replay::new());
        models.pins = Some(scratch_pins("gone"));
        let here = std::path::Path::new("/projects/site");
        let work = AccountRef::new("gemini", "work");
        models.credentials.add(work.clone(), Credential::ApiKey(Secret::new(GEMINI_KEY))).await.unwrap();
        models.pin(here, Some(work.clone())).await.unwrap();
        // Removed behind Nixxa's back (another tool, or an environment variable unset).
        models.credentials.remove(&work).await.unwrap();
        let why = models.pinned(here).await.unwrap_err();
        assert!(why.contains("pinned to gemini:work, which no longer exists"), "{why}");
    }

    #[tokio::test]
    async fn a_bad_key_or_a_missing_model_is_never_saved() {
        let replay = Replay::new();
        replay.push(400, serde_json::json!({ "error": { "code": 400, "message": format!("API key not valid. {GEMINI_KEY}"), "status": "INVALID_ARGUMENT", "details": [{ "reason": "API_KEY_INVALID" }] } }).to_string());
        let models = replaying(&replay);
        let err = models.list_key_models(crate::providers::GEMINI, &Secret::new(GEMINI_KEY), None).await.unwrap_err();
        assert!(err.contains("Google rejected the key") && !err.contains(GEMINI_KEY), "{err}");
        let replay = Replay::new();
        replay.push_fixture("gemini/fixtures/models_2.json");
        let models = replaying(&replay);
        let err = models
            .save_key_provider(crate::providers::GEMINI, Secret::new(GEMINI_KEY), None, "gemini-3.8-flash")
            .await
            .unwrap_err();
        assert!(err.contains("doesn't offer the model"), "{err}");
        assert_eq!(models.start_account().await, None, "nothing saved");
        assert!(models.list_key_models(crate::providers::OPENAI, &Secret::new("has space"), None).await.is_err());
    }

    #[tokio::test]
    async fn a_custom_server_keeps_its_url_with_the_account() {
        let replay = Replay::new();
        replay.push_fixture("openai_compat/fixtures/models_local.json");
        let models = replaying(&replay);
        let url = "https://llm.example.com/v1".to_string();
        models
            .save_key_provider(
                crate::providers::CUSTOM,
                Secret::new("sk-custom-0000-1111"),
                Some(url.clone()),
                "qwen3-8b",
            )
            .await
            .unwrap();
        let account = AccountRef::new("custom", SETUP_LABEL);
        assert_eq!(models.credentials.setting("url.custom:default").await.unwrap(), Some(url));
        assert_eq!(models.brain_for(&account).await.unwrap().describe().provider, ProviderId::new("custom"));
    }

    #[tokio::test]
    async fn the_start_account_is_the_one_last_set_up() {
        let replay = Replay::new();
        replay.push_fixture("openai_compat/fixtures/models_local.json").push(200, r#"{"id":"claude-sonnet-5-5"}"#);
        let models = replaying(&replay);
        models.save_local(LOCAL_URL, "qwen3-8b").await.unwrap();
        assert_eq!(models.start_account().await, Some(local_account()));
        models.save_key(Secret::new("sk-ant-test-key-abcd")).await.unwrap();
        assert_eq!(
            models.start_account().await,
            Some(AccountRef::new(ANTHROPIC, SETUP_LABEL)),
            "the key set up last wins"
        );
    }

    #[tokio::test]
    async fn a_local_account_without_a_model_needs_setup() {
        let models = replaying(&Replay::new());
        models.credentials.add(local_account(), Credential::Local { base_url: LOCAL_URL.into() }).await.unwrap();
        assert_eq!(models.start_account().await, Some(local_account()), "the local default");
        let err = models.brain_for(&local_account()).await.err().unwrap();
        assert_eq!(err, "no model is chosen for local:default yet");
    }

    /// Stage 9 PR D (D-114, D-115): a cloud account is checked through its cloud's tool (a fake
    /// gcloud here) and a one-token request, stores only the profile's name and where it points,
    /// and thinks through its route; its token is fingerprinted, never stored; a tool that says
    /// no leaves nothing behind.
    #[tokio::test]
    async fn stage_nine_a_cloud_account_is_set_up_from_its_profile_and_thinks_through_its_cloud() {
        use nixxa_accounts::cloud::CloudSource;
        use nixxa_contracts::{CloudSession, Credentials};

        const TOKEN: &str = "ya29.gcloud-token-never-stored-1f4b";
        struct Gcloud(Option<&'static str>);
        #[async_trait::async_trait]
        impl CloudSource for Gcloud {
            fn provider(&self) -> ProviderId {
                ProviderId::new("vertex")
            }
            async fn session(&self, profile: &str) -> Result<CloudSession, String> {
                assert_eq!(profile, "prod", "the profile typed is the one asked for");
                match self.0 {
                    Some(why) => Err(why.into()),
                    None => Ok(CloudSession::Bearer { token: Secret::new(TOKEN), expires_at: None }),
                }
            }
        }

        let replay = Replay::new();
        replay.push(200, "{}").push_fixture("gemini/fixtures/text.sse");
        let models = replaying_with_clouds(&replay, vec![Arc::new(Gcloud(None))]);
        let place = CloudPlace::Vertex { project: "my-project".into(), location: "global".into() };
        let info = models.save_cloud("prod", place.clone(), "gemini-3.8-flash").await.unwrap();
        let account = AccountRef::new("vertex", "default");
        assert_eq!(
            (info.account.clone(), info.method, info.hint.as_deref()),
            (account.clone(), nixxa_contracts::AuthMethod::Cloud, Some("prod"))
        );
        assert_eq!(models.start_account().await, Some(account.clone()), "the account set up last starts sessions");
        assert_eq!(replay.request_bodies()[0]["generationConfig"]["maxOutputTokens"], 1, "checked with one token");

        let brain = models.brain_for(&account).await.unwrap();
        assert_eq!(brain.describe().provider.as_str(), "vertex");
        let context = nixxa_contracts::Context {
            session: SessionId::new("s"),
            account: account.clone(),
            model: None,
            instructions: "x".into(),
            primer: nixxa_contracts::Primer::default(),
            messages: vec![nixxa_contracts::Message::text(
                nixxa_contracts::Role::User,
                "hello",
                nixxa_contracts::Timestamp(0),
            )],
            sandbox_actions: vec![],
            knowledge_tools: vec![],
            planning: false,
            limits: nixxa_contracts::Limits::default(),
        };
        use futures::StreamExt;
        let events: Vec<_> = brain.think(context).await.unwrap().collect().await;
        assert!(events.iter().all(Result::is_ok), "{events:?}");
        assert!(replay.request_bodies()[1]["contents"].is_array(), "the turn went to Vertex's Gemini");

        // Held while in use, so the scrubber finds it; stored nowhere.
        assert_eq!(models.credentials.fingerprints().await.unwrap().find(TOKEN).len(), 1);
        let place_json = models.credentials.setting(&place_setting(&account)).await.unwrap().unwrap();
        assert_eq!(serde_json::from_str::<CloudPlace>(&place_json).unwrap(), place);
        assert!(!place_json.contains(TOKEN));

        let models = replaying_with_clouds(&Replay::new(), vec![Arc::new(Gcloud(Some("run `gcloud auth login`")))]);
        let err = models.save_cloud("prod", place, "gemini-3.8-flash").await.unwrap_err();
        assert!(err.contains("gcloud auth login"), "{err}");
        assert!(models.credentials.list(None).await.unwrap().is_empty(), "nothing is saved");
    }

    /// Stage 9 exit criterion (#13): a local model runs with its profile's real context size,
    /// the size the server has it loaded with, capped by the profile, and its profile's settings.
    #[tokio::test]
    async fn stage_nine_a_local_model_runs_with_its_profiles_real_context_size() {
        let loaded =
            |n: u64| format!(r#"{{"id":"qwen3-8b","object":"model","state":"loaded","loaded_context_length":{n}}}"#);
        let replay = Replay::new();
        replay.push_fixture("openai_compat/fixtures/models_local.json");
        for n in [131_072, 131_072] {
            replay.push(200, loaded(n)).push_fixture("openai_compat/fixtures/text.sse");
        }
        let models = replaying(&replay);
        models.save_local(LOCAL_URL, "qwen3-8b").await.unwrap();
        let account = local_account();
        let long = "x".repeat(20_000);
        let context = || nixxa_contracts::Context {
            session: SessionId::new("s"),
            account: account.clone(),
            model: None,
            instructions: "x".into(),
            primer: nixxa_contracts::Primer::default(),
            messages: vec![
                nixxa_contracts::Message::text(nixxa_contracts::Role::User, &long, nixxa_contracts::Timestamp(0)),
                nixxa_contracts::Message::text(nixxa_contracts::Role::Agent, "ok", nixxa_contracts::Timestamp(0)),
                nixxa_contracts::Message::text(nixxa_contracts::Role::User, "and?", nixxa_contracts::Timestamp(0)),
            ],
            sandbox_actions: vec![],
            knowledge_tools: vec![],
            planning: false,
            limits: nixxa_contracts::Limits::default(),
        };
        use futures::StreamExt;
        // Loaded at 128k, the profile's defaults: everything fits.
        let brain = models.brain_for(&account).await.unwrap();
        let _: Vec<_> = brain.think(context()).await.unwrap().collect().await;
        assert!(replay.request_bodies()[0]["messages"].to_string().contains(&long));
        // The profile caps it at 4096 and asks for its own settings: the long exchange goes.
        let capped = Profile {
            context_window: Some(4_096),
            max_output_tokens: Some(512),
            temperature: Some(0.2),
            ..models.profile(&account).await.unwrap()
        };
        models.save_profile(&account, &capped).await.unwrap();
        let brain = models.brain_for(&account).await.unwrap();
        let _: Vec<_> = brain.think(context()).await.unwrap().collect().await;
        let sent = replay.request_bodies()[1].clone();
        assert!(!sent["messages"].to_string().contains(&long), "trimmed to the profile's 4096");
        assert_eq!(
            (sent["max_tokens"].clone(), sent["temperature"].clone()),
            (serde_json::json!(512), serde_json::json!(0.2))
        );
    }

    #[tokio::test]
    async fn a_profile_that_cant_be_read_or_used_is_said_never_the_defaults() {
        let models = replaying(&Replay::new());
        let account = local_account();
        models.credentials.add(account.clone(), Credential::Local { base_url: LOCAL_URL.into() }).await.unwrap();
        assert_eq!(models.profile(&account).await, Ok(Profile::default()), "none saved: the server's own");
        models.credentials.set_setting(&profile_setting(&account), Some("{not json")).await.unwrap();
        assert!(models.profile(&account).await.unwrap_err().contains("can't be read"));
        models.credentials.set_setting(&profile_setting(&account), Some(r#"{"temperature":9}"#)).await.unwrap();
        assert!(models.profile(&account).await.unwrap_err().contains("temperature"));
        models.credentials.set_setting(&model_setting(&account), Some("qwen3-8b")).await.unwrap();
        assert!(models.brain_for(&account).await.err().unwrap().contains("can't be used"), "no brain on a bad profile");
        let bad = Profile { top_p: Some(2.0), ..Profile::default() };
        assert!(models.save_profile(&account, &bad).await.is_err(), "never saved");
    }

    #[tokio::test]
    async fn the_profile_screen_hears_what_the_server_has_loaded() {
        let replay = Replay::new();
        replay.push(
            200,
            r#"{"id":"openai/gpt-oss-20b","object":"model","state":"not-loaded","max_context_length":131072}"#,
        );
        let models = replaying(&replay);
        let account = local_account();
        models.credentials.add(account.clone(), Credential::Local { base_url: LOCAL_URL.into() }).await.unwrap();
        models.credentials.set_setting(&model_setting(&account), Some("openai/gpt-oss-20b")).await.unwrap();
        let data = models.profile_view(&account).await.unwrap();
        assert_eq!(data.context, Ok(ServerContext::NotLoaded { max: Some(131_072) }));
        assert_eq!(data.preset.map(|(name, _)| name), Some("gpt-oss"));
        assert_eq!(data.model, "openai/gpt-oss-20b");
    }

    /// Stage 3, offline, with a local model: the real wiring picks the local brain for the saved
    /// account, it proposes a sandbox action, it is approved, and the answer streams in, at no cost.
    #[tokio::test]
    async fn stage_three_end_to_end_with_a_recorded_local_model() {
        let replay = Replay::new();
        // Before each step the brain asks LM Studio what context the model is loaded with (D-109).
        let loaded = r#"{"id":"qwen3-8b","object":"model","state":"loaded","loaded_context_length":32768}"#;
        replay
            .push_fixture("openai_compat/fixtures/models_local.json")
            .push(200, loaded)
            .push_fixture("openai_compat/fixtures/tool_call.sse")
            .push(200, loaded)
            .push_fixture("openai_compat/fixtures/text.sse");
        let models = replaying(&replay);
        models.save_local(LOCAL_URL, "qwen3-8b").await.unwrap();
        assert_eq!(
            models.profile(&local_account()).await,
            Ok(nixxa_brain::preset("qwen3-8b").unwrap().1),
            "its preset"
        );
        let account = models.start_account().await.unwrap();
        let brain = models.brain_for(&account).await.unwrap();

        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let mut controller = controller(
            brain,
            account.clone(),
            workspace(&std::env::temp_dir().join("nixxa-e2e-local")),
            &sandboxed(),
            Arc::new(MemoryStore::default()),
            &UiLink::new(ui_tx, AutoApprove::default()),
            test_services(),
        );
        controller.start_session().await.expect("session starts");
        let task = tokio::spawn(async move { controller.run(cmd_rx).await });

        let mut app = App::new(false);
        let prompts = drive(&mut app, &mut ui_rx, &cmd_tx, "list the project").await;
        assert_eq!(app.account, Some(account));
        assert_eq!(app.brain.as_ref().unwrap().model, "qwen3-8b");
        assert_eq!(prompts, 1);
        assert_eq!(app.activity[0].state, ActivityState::Done);
        let said: Vec<_> = app.conversation.iter().map(|e| (e.speaker, e.text.as_str())).collect();
        assert_eq!(
            said,
            vec![
                (Speaker::User, "list the project"),
                (Speaker::Agent, "Let me look."),
                (Speaker::Agent, "Hello there.")
            ]
        );
        assert_eq!(app.cost_micro_usd, 0, "a local model costs nothing");
        cmd_tx.send(Command::Shutdown).await.unwrap();
        task.await.unwrap();
    }

    const OPENROUTER_KEY: &str = "sk-or-v1-signed-in-key-for-tests-5e5e";

    #[tokio::test]
    async fn a_signed_in_key_and_model_are_saved_and_become_the_start_account() {
        let replay = Replay::new();
        replay
            .push(200, r#"{"data":{"label":"nixxa","limit":null,"usage":0}}"#)
            .push_fixture("openai_compat/fixtures/models_rich.json");
        let models = replaying(&replay);
        let info = models.save_openrouter(Secret::new(OPENROUTER_KEY), "vendor/tool-model").await.expect("saved");
        let account = AccountRef::new(OPENROUTER, SETUP_LABEL);
        assert_eq!(info.account, account);
        assert_eq!(info.method, nixxa_contracts::AuthMethod::SignIn);
        assert_eq!(info.hint.as_deref(), Some("5e5e"));
        assert_eq!(models.start_account().await, Some(account.clone()));
        assert_eq!(
            models.credentials.get(&account).await.unwrap(),
            Credential::BearerToken { token: Secret::new(OPENROUTER_KEY), expires_at: None, refresh: None }
        );
        let brain = models.brain_for(&account).await.unwrap();
        assert_eq!(brain.describe().model, "vendor/tool-model");
    }

    #[tokio::test]
    async fn a_rejected_openrouter_key_is_not_saved() {
        let replay = Replay::new();
        replay.push(401, r#"{"error":{"message":"No auth credentials found","code":401}}"#);
        let models = replaying(&replay);
        let err = models.save_openrouter(Secret::new(OPENROUTER_KEY), "vendor/tool-model").await.unwrap_err();
        assert_eq!(err, "No auth credentials found");
        assert!(!err.contains(OPENROUTER_KEY));
        assert_eq!(models.start_account().await, None);
    }

    #[tokio::test]
    async fn openrouters_models_are_listed_with_the_signed_in_key() {
        let replay = Replay::new();
        replay.push_fixture("openai_compat/fixtures/models_rich.json");
        let models = replaying(&replay);
        let listed = models.list_openrouter_models(&Secret::new(OPENROUTER_KEY)).await.unwrap();
        assert_eq!(listed.iter().filter(|m| m.supports_tools == Some(true)).count(), 2);
    }

    /// Every file under `dir`, recursively.
    fn files_under(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                files.extend(files_under(&path));
            } else {
                files.push(path);
            }
        }
        files
    }

    /// The whole first-run setup, with logs going to a fresh data directory: the key reaches the
    /// keychain (in memory here) and nowhere else: not the screen, not a log, not any file.
    #[tokio::test]
    async fn setup_never_writes_the_key_to_the_screen_logs_or_disk() {
        const KEY: &str = "sk-ant-api03-DISKCHECK-SECRET-9q8r";
        let data = std::env::temp_dir().join(format!("nixxa-setup-disk-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        crate::logging::tests::enable_every_callsite();
        let appender = crate::logging::appender(&data.join("nixxa").join("logs")).unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(appender)
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);

        let replay = Replay::new();
        replay.push(200, r#"{"id":"claude-sonnet-5-5"}"#);
        let anthropic = replaying(&replay);
        let mut app = App::new(false);
        app.setup_available = true;
        app.open_setup(true);
        app.handle_key(key(KeyCode::Char('1')));
        app.paste(KEY);
        let mut screens = vec![crate::ui::tests::screen(&mut app, 120, 24)];
        let effects = app.handle_key(key(KeyCode::Enter));
        let [Effect::SaveKey(secret)] = effects.as_slice() else { panic!("expected SaveKey, got {effects:?}") };
        screens.push(crate::ui::tests::screen(&mut app, 120, 24));
        let result = anthropic.save_key(secret.clone()).await;
        app.account_saved(&result);
        screens.push(crate::ui::tests::screen(&mut app, 120, 24));
        drop(guard);

        let account = AccountRef::new(ANTHROPIC, SETUP_LABEL);
        assert_eq!(anthropic.credentials.get(&account).await.unwrap(), Credential::ApiKey(Secret::new(KEY)), "stored");
        for screen in &screens {
            assert!(!screen.contains("DISKCHECK") && !screen.contains("sk-ant-api03"), "on screen:\n{screen}");
        }
        let files = files_under(&data);
        assert!(!files.is_empty(), "the log was written under the data dir");
        let mut log = String::new();
        for file in &files {
            // SQLite removes `-wal` and `-shm` when its last connection closes, which may be now.
            let bytes = match std::fs::read(file) {
                Ok(bytes) => bytes,
                // Only a file that is gone is skipped; any other read error fails the test.
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => panic!("{}: {err}", file.display()),
            };
            assert!(!String::from_utf8_lossy(&bytes).contains("DISKCHECK"), "the key is in {}", file.display());
            log.push_str(&String::from_utf8_lossy(&bytes));
        }
        assert!(log.contains("API key saved to the OS keychain"), "{log}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn settings_reach_the_brain_config() {
        let settings = Settings {
            model: Some("claude-opus-5-5".into()),
            effort: Some(nixxa_brain::Effort::Medium),
            ..Settings::default()
        };
        let config = config(&settings);
        assert_eq!(config.model, "claude-opus-5-5");
        assert_eq!(config.effort, Some(nixxa_brain::Effort::Medium));
    }
}

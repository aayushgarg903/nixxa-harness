//! TUI state: what is on screen and how keys change it. No terminal I/O here, so all of it is
//! unit-testable; `ui` draws it and `tui` drives it.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use nixxa_contracts::RedactionSource;
use nixxa_contracts::{
    AccountRef, Action, ActionRequest, ApprovalMode, BrainInfo, ChecksOutcome, Content, Event, Observation, Outcome,
    PlanOutcome, Role, SandboxAction, SandboxCapabilities, SessionId, SourceId, SourceInfo, Verdict,
};
use nixxa_controller::scrub::{Found, Scrubber};
use nixxa_controller::{Command, UserMessage};

use crate::plan_view::PlanView;
use crate::ports::{AutoApprove, PendingApproval, PendingPlanApproval};
use nixxa_accounts::methods::openrouter::KEYS_PAGE;
use nixxa_brain::ModelInfo;
use nixxa_contracts::{AccountInfo, AuthMethod, NetworkAccess, NetworkPolicy, SandboxEvent, Secret};

use crate::accounts_view::{AccountsKey, AccountsView};
use crate::knowledge_view::{KnowledgeKey, KnowledgeRow, KnowledgeView};
use crate::mcp_view::{McpKey, McpRow, McpView};
use crate::network::{self, Mode, NetworkPanel, PanelKey};
use crate::notify::{Alert, Channels, Finished, Notifications};
use crate::place::{Place, PlacePicker};
use crate::policy_view::{Pending, PolicyKey, PolicyView};
use crate::profile_view::{ProfileKey, ProfileView};
use crate::replay::{ReplayKey, ReplayView};
use crate::sessions::{ListKey, SessionList};
use crate::setup::Setup;
use crate::terminal::{self, PaneKey, TerminalPane};
use crate::undo::{Checkpoints, UndoView, ViewKey};
use crate::worktree::Worktree;
use crate::worktree_view::{WorktreeKey, WorktreeRow, WorktreeView};

use nixxa_contracts::TerminalSize;

/// How long a first ctrl-c waits for a second one to quit.
const QUIT_WINDOW: Duration = Duration::from_secs(2);
/// How long switching to Auto in This directory waits for the confirming second shift-tab.
pub(crate) const CONFIRM_AUTO_WINDOW: Duration = Duration::from_secs(5);

/// Where keys go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Focus {
    Input,
    /// The transcript: ↑/↓ choose an action's line, pgup/pgdn scroll (D-164).
    Conversation,
    /// The full-screen terminal (`ctrl+t`): typing into the shell, or its own keys after `ctrl+]`.
    Terminal,
}

impl Focus {
    /// Where `tab` goes: between the input and the transcript. The terminal keeps the keys
    /// while it fills the screen; `ctrl+t` leaves it.
    fn next(self) -> Self {
        match self {
            Self::Input => Self::Conversation,
            Self::Conversation => Self::Input,
            Self::Terminal => Self::Terminal,
        }
    }
}

/// Who a conversation entry is from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Speaker {
    User,
    Agent,
    System,
    Error,
}

/// One entry in the conversation pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) speaker: Speaker,
    pub(crate) text: String,
}

/// The tokens one session has used, for the left pane: everything sent and received, the share
/// the provider served from its cache, and the latest step's input (the context in use).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TokenMeter {
    pub(crate) input: u64,
    pub(crate) output: u64,
    pub(crate) cached: u64,
    pub(crate) last_input: u64,
}

/// One line of the input's suggestion popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hint {
    /// What completing it puts in the input.
    pub(crate) text: String,
    /// What it does, shown beside it.
    pub(crate) description: String,
}

/// What the input is completing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Completing {
    /// A slash command.
    Slash,
    /// A file mention, `@path`.
    Mention,
}

/// The token at the end of the input, and what it may become.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Completion {
    /// Where the token starts in the input.
    pub(crate) start: usize,
    /// The token as typed, with its `/` or `@`.
    pub(crate) typed: String,
    pub(crate) kind: Completing,
    pub(crate) hints: Vec<Hint>,
}

/// Where an action is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActivityState {
    Proposed,
    Asking,
    Running,
    Done,
    Denied,
    Failed,
}

/// One action: a line in the transcript, its output under it while expanded.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Activity {
    /// How many conversation entries came before it: where it sits in the transcript.
    pub(crate) at: usize,
    pub(crate) request: ActionRequest,
    pub(crate) state: ActivityState,
    pub(crate) observation: Option<Observation>,
    /// Approved by Auto mode rather than by the user.
    pub(crate) auto_approved: bool,
}

/// Where a happening sits in the transcript: after this many conversation entries and actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Mark {
    pub(crate) message: usize,
    pub(crate) action: usize,
}

/// Something the transcript shows as a line of its own: not an action of the agent's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Happening {
    /// A background job of the agent's ended.
    JobEnded { job: nixxa_contracts::JobId, command: String, exit_code: Option<i32>, status: String },
    /// The controller started a turn for these ended jobs.
    WakeUp { jobs: Vec<nixxa_contracts::JobId> },
    /// No checkpoint could be taken: what it was for can't be undone (D-072).
    NotUndoable { label: String, reason: String },
    /// The agent proposed a plan; its steps follow as actions (D-087).
    Plan { summary: String, steps: usize },
    /// A plan ended.
    PlanEnded { what: String, how: String, ok: bool },
    /// A run of the project's checks ended (D-086).
    Checks { text: String, ok: bool },
}

/// How a plan ended, in words for the activity pane: what happened, and a short word for it.
fn plan_words(outcome: &PlanOutcome) -> (String, String) {
    match outcome {
        PlanOutcome::Finished => ("every step ran as expected".into(), "done".into()),
        PlanOutcome::Stopped { step, why } => (format!("stopped at {step}: {why}"), "stopped".into()),
        PlanOutcome::Invalid { reasons } => {
            (format!("sent back to the agent: {}", reasons.join("; ")), "invalid".into())
        }
        PlanOutcome::Rejected => ("you rejected it".into(), "rejected".into()),
        PlanOutcome::Feedback => ("you asked for another plan".into(), "feedback".into()),
        PlanOutcome::Interrupted => ("interrupted".into(), "stopped".into()),
    }
}

/// Where a redacted secret was, in words.
fn redaction_from(source: &RedactionSource) -> String {
    match source {
        RedactionSource::UserMessage => "your message".into(),
        RedactionSource::TerminalShare => "the terminal lines in your message".into(),
        RedactionSource::FileRead { path } => format!("`{path}`"),
        RedactionSource::FileEdit { path } => format!("the edit of `{path}`"),
        RedactionSource::CommandOutput { action } => format!("the output of command {action}"),
        RedactionSource::JobOutput { job } => format!("the output of job {job}"),
        RedactionSource::JobNote => "a note that a job ended".into(),
        RedactionSource::NetworkRequest { action } => format!("a URL that command {action} requested"),
        RedactionSource::Knowledge { source } => format!("what {source} returned"),
        RedactionSource::ActionResult { action } => format!("the result of action {action}"),
        RedactionSource::Notice => "a note from Nixxa".into(),
        RedactionSource::ResumedHistory => "the resumed session's history".into(),
        RedactionSource::ProjectRules { file } => format!("the project rules in `{file}`"),
        RedactionSource::CheckOutput { command } => format!("the output of the check `{command}`"),
    }
}

/// The hosts a policy asks for, with where each request came from, for the network panel.
fn requested_hosts(policy: &nixxa_contracts::ProjectPolicy) -> Vec<(nixxa_contracts::DomainRule, String)> {
    policy
        .network
        .iter()
        .filter_map(|rule| Some((nixxa_contracts::DomainRule::parse(&rule.pattern).ok()?, rule.source.to_string())))
        .collect()
}

/// Whether a character key types its character. A ctrl shortcut doesn't, except ctrl+alt:
/// on Windows, AltGr arrives as ctrl+alt and is how many layouts type `@`, `€` or `{`.
pub(crate) fn types_text(key: &KeyEvent) -> bool {
    !key.modifiers.contains(KeyModifiers::CONTROL) || key.modifiers.contains(KeyModifiers::ALT)
}

/// What the UI loop must do after a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Effect {
    Send(Command),
    Quit,
    /// Check this key with the provider, then store it.
    SaveKey(Secret),
    /// Keep the accounts in the encrypted file: open it with this passphrase, or create it
    /// (D-090).
    UseVault {
        passphrase: Secret,
        create: bool,
    },
    /// Go on without a place to keep accounts this session.
    SkipVault,
    /// Move the encrypted file's accounts into the keychain, which works again (D-090).
    ImportVault {
        passphrase: Secret,
    },
    /// Use the keychain and leave the encrypted file alone, as the user chose.
    KeepKeychain,
    /// Ask the local server at this URL for its models.
    ListModels(String),
    /// List a key provider's models with this key (its free check of the key).
    ListKeyModels {
        provider: crate::providers::KeyProvider,
        url: Option<String>,
        key: Secret,
    },
    /// Check the key and model with the provider, then store the account.
    SaveKeyProvider {
        provider: crate::providers::KeyProvider,
        url: Option<String>,
        key: Secret,
        model: String,
    },
    /// Get a session from the cloud's tool for the profile, check the model answers there, then
    /// store the account: the profile's name, where it points and the model, never the session
    /// (D-114).
    SaveCloud {
        profile: String,
        place: crate::cloud::CloudPlace,
        model: String,
    },
    /// Check the provider offers this model to the key in the environment, then save the
    /// model choice (never the key).
    SaveEnvModel {
        provider: crate::providers::KeyProvider,
        model: String,
    },
    /// Check the local server offers this model, then store the account.
    SaveLocal {
        url: String,
        model: String,
    },
    /// Start a sign-in: OpenRouter's browser flow, or Anthropic's code-paste one.
    StartSignIn(crate::setup::SignInKind),
    /// Stop the sign-in, and forget its key or code if it already arrived.
    CancelSignIn,
    /// The code Anthropic's callback page showed, for the sign-in waiting for it (a
    /// [`Secret`]: it is single-use, but it authorizes the exchange).
    FinishSignIn(Secret),
    /// Check the signed-in OpenRouter key and this model, then store the account.
    SaveOpenRouter {
        model: String,
    },
    /// The user chose where the agent works (the start-up question).
    ChoosePlace(Place),
    /// Read the accounts, with their models, usage, default and pin, for the accounts screen.
    ListAccounts,
    /// Think with this account in the open session, from its next turn on (D-104).
    SwitchAccount(AccountRef),
    /// Start sessions with this account.
    DefaultAccount(AccountRef),
    /// Pin this account to the directory Nixxa runs in, or (`None`) unpin it (D-105).
    PinAccount(Option<AccountRef>),
    RenameAccount {
        account: AccountRef,
        label: String,
    },
    RemoveAccount(AccountRef),
    /// Read a local account's model profile and what its server says, for the profile screen.
    LoadProfile(AccountRef),
    /// Save a local account's model profile.
    SaveProfile {
        account: AccountRef,
        profile: nixxa_brain::Profile,
    },
    /// List an account's models, to change its model.
    ListAccountModels(AccountRef),
    /// Check and save a new model for an account.
    SaveAccountModel {
        account: AccountRef,
        model: String,
    },
    /// Read the stored sessions for the session list.
    ListSessions,
    /// Search stored transcripts for the session list.
    SearchSessions(String),
    /// Apply this network policy to the sandbox (the network settings, `ctrl+n`).
    SetNetwork(nixxa_contracts::NetworkPolicy),
    /// End the running session (it is already saved) and continue this stored one.
    Resume(SessionId),
    /// Read this stored session for the replay view (read-only: it never resumes it).
    LoadReplay(SessionId),
    /// Write this stored session's audit export (JSONL, Markdown and HTML).
    Export(SessionId),
    /// Open the user's terminal in the sandbox, at this size (`ctrl+t`).
    OpenTerminal(TerminalSize),
    /// Bytes for the terminal's shell: what the user typed or pasted there. Never approved,
    /// never sent to the agent.
    TerminalInput(Vec<u8>),
    /// Ask the sandbox what changed since this checkpoint, for the undo view.
    UndoDiff(nixxa_contracts::CheckpointId),
    /// Read the policy files again, to see whether they changed (#5).
    ReadPolicy,
    /// Keep the user's confirmation of the project's checks, and send them to the session.
    ConfirmChecks,
    /// Put the policy change the user accepted in force: tell the controller and, when the
    /// protected paths changed (`remount`), the sandbox.
    AcceptPolicy {
        pending: Box<Pending>,
        remount: bool,
    },
    /// Have this source index the workspace, through the controller (`/index`).
    Index(nixxa_contracts::SourceId),
    /// List Nixxa's worktrees of this repository, with each one's changes (the review, D-150).
    ListWorktrees,
    /// Read the whole diff of a worktree.
    WorktreeDiff(Worktree),
    /// Merge a worktree's branch into the checked-out one.
    MergeWorktree(Worktree),
    /// Remove a worktree and its branch.
    RemoveWorktree(Worktree),
}

/// Everything the TUI shows.
pub(crate) struct App {
    pub(crate) color: bool,
    pub(crate) session: Option<SessionId>,
    pub(crate) account: Option<AccountRef>,
    pub(crate) brain: Option<BrainInfo>,
    pub(crate) sandbox: Option<SandboxCapabilities>,
    pub(crate) sources: Vec<SourceInfo>,
    /// Ask, Plan, Auto or LOCKED (D-052, D-083); shift-tab and `m` switch.
    pub(crate) mode: ApprovalMode,
    /// The mode a session starts in: `default_mode` in config.toml, Auto unless it says
    /// otherwise (D-163). A new tab, and each session shown in it, starts here.
    start_mode: ApprovalMode,
    /// Shared with the approval port, which approves by itself while it is on.
    pub(crate) auto: AutoApprove,
    /// Until when a second shift-tab confirms Auto in This directory.
    confirm_auto_until: Option<Instant>,
    /// Whether the agent works in This directory (not isolated): Auto needs a confirmation.
    pub(crate) here: bool,
    pub(crate) cost_micro_usd: u64,
    /// Some step's cost isn't known (no price for its model, or its stream was cut before the
    /// provider said): the total is a floor (D-103).
    pub(crate) cost_unknown: bool,
    /// What is left of the configured budgets, as the controller last said (Stage 14).
    pub(crate) budget_left: Option<nixxa_contracts::BudgetLeft>,
    pub(crate) conversation: Vec<Entry>,
    /// Text streamed for the agent message being written; replaced by the final message.
    pub(crate) streaming: Option<String>,
    /// Messages sent while a turn was running, waiting for the controller to start them.
    pub(crate) queued: VecDeque<String>,
    pub(crate) activity: Vec<Activity>,
    /// The action chosen in the transcript; `None` = the newest, which `ctrl+o` then expands.
    selected: Option<usize>,
    /// The actions whose output shows under their line (`ctrl+o`, D-164).
    pub(crate) expanded: std::collections::BTreeSet<usize>,
    /// The chosen action moved: the next draw scrolls its line into view.
    pub(crate) reveal: bool,
    /// Lines scrolled up from the bottom of the transcript.
    pub(crate) scroll_back: usize,
    /// The transcript's line count at the last draw: new lines don't move what is being read
    /// while scrolled back.
    pub(crate) seen_lines: usize,
    pub(crate) input: String,
    /// The chosen line of the suggestion popup.
    selected_hint: usize,
    /// `esc` hid the popup; the next change to the input shows it again.
    hints_hidden: bool,
    /// The workspace's files, for `@` mentions, looked at once.
    files: Option<Vec<String>>,
    /// Where `@` mentions are looked for: the files the agent can see, none in an empty sandbox.
    pub(crate) mention_root: Option<PathBuf>,
    pub(crate) focus: Focus,
    approvals: VecDeque<PendingApproval>,
    /// The approval prompt's chosen option: 0 allows, 1 denies. Arrows move it, Enter answers.
    pub(crate) approval_choice: usize,
    /// A plan waiting for the user (plan mode, #2), and its view.
    pub(crate) plan: Option<(PendingPlanApproval, PlanView)>,
    /// The project's checks (D-085): found, and whether the user confirmed them.
    pub(crate) checks: Option<(crate::checks::Checks, bool)>,
    /// The checks loop, for the status bar: `checks: green`, `checks: fixing (3 left)`…
    pub(crate) checks_status: Option<(String, bool)>,
    /// A newer release, when the daily check found one (D-189): the status line shows it.
    pub(crate) update: Option<crate::update::Release>,
    pub(crate) busy: bool,
    /// The spinner's step while a turn runs; the terminal loop's tick moves it (#4).
    pub(crate) spinner: usize,
    /// When the running turn started: the thinking line counts its seconds from here (D-197).
    pub(crate) turn_started: Option<Instant>,
    /// The reasoning streamed this turn (D-198): the thinking line shows it when expanded.
    pub(crate) reasoning: String,
    /// The last thing the model streamed was reasoning, not its answer or an action.
    pub(crate) reasoning_now: bool,
    /// Whether the thinking line is expanded to show the reasoning.
    pub(crate) thinking_open: bool,
    /// The row the thinking line was last drawn on: a click there expands or folds it.
    pub(crate) thinking_row: Option<u16>,
    /// The left pane (`ctrl+l`) is shown: the title, the context, the skills and the MCP servers.
    pub(crate) sidebar: bool,
    /// Tokens this session sent, got back, had served from cache, and the last step's input.
    pub(crate) tokens: TokenMeter,
    /// The MCP servers this session was configured with, by name: their sources carry the status.
    pub(crate) mcp: Vec<String>,
    pub(crate) notice: Option<String>,
    pub(crate) ended: bool,
    last_ctrl_c: Option<Instant>,
    /// An `/auto` in This directory waiting for a second one.
    auto_again: bool,
    /// A busy tab's `ctrl-w` waiting for a second press.
    confirm_close_until: Option<Instant>,
    /// The setup screen, when open.
    pub(crate) setup: Option<Setup>,
    /// Whether the setup form can be opened (not with `--fake`).
    pub(crate) setup_available: bool,
    /// The start-up question (sandbox or this directory), until it is answered. It sits above
    /// everything else, the setup screen included.
    pub(crate) place: Option<PlacePicker>,
    /// The directory Nixxa was started in (or the worktree since), shown by the start-up
    /// question and short in the status line.
    pub(crate) directory: String,
    /// The same directory, to tell its sessions from the others in the session list.
    pub(crate) root: PathBuf,
    /// The session list (`ctrl-s`), when open.
    pub(crate) sessions: Option<SessionList>,
    /// The replay of a stored session (#4, Stage 14), when open: read-only, never resumed.
    pub(crate) replay: Option<ReplayView>,
    /// The accounts screen (`/connect`, D-106).
    pub(crate) accounts: Option<AccountsView>,
    /// A local account's model profile, over the accounts screen (#13, D-110).
    pub(crate) profile: Option<ProfileView>,
    /// The network settings (`ctrl+n`) and the recent requests.
    pub(crate) network: NetworkPanel,
    /// The policy in force and where each rule came from (`ctrl+p`, #5).
    pub(crate) policy: PolicyView,
    /// The knowledge panel (`ctrl-k`, D-148), when open.
    pub(crate) knowledge: Option<KnowledgeView>,
    /// The MCP servers panel (`/mcp`, D-196), when open.
    pub(crate) mcp_view: Option<McpView>,
    /// The worktree review (`ctrl-r`, Stage 13, D-150), when open.
    pub(crate) worktrees: Option<WorktreeView>,
    /// The session's sources as one set: the panel turns sources off here, and the
    /// controller reads the same set.
    pub(crate) knowledge_sources: Option<Arc<nixxa_knowledge::Sources>>,
    /// Where each source lives, for the panel (`ctrl-k`).
    pub(crate) knowledge_details: std::collections::HashMap<SourceId, String>,
    /// The user's terminal (`ctrl+t`).
    pub(crate) terminal: TerminalPane,
    /// Job ends and wake-ups, each with how many actions came before it (where it goes in the
    /// activity pane).
    pub(crate) happenings: Vec<(Mark, Happening)>,
    /// The badge, presence and alerts (D-069).
    pub(crate) notifications: Notifications,
    /// Whether the running turn was started by the controller for ended jobs.
    woken: bool,
    /// The checkpoints of this run (D-072).
    pub(crate) checkpoints: Checkpoints,
    /// The undo view (`/undo`, `ctrl+z`), when open.
    pub(crate) undo: Option<UndoView>,
    /// The session's secret scrubber, the controller's own, to show what a message will have
    /// replaced before it is sent (D-077).
    pub(crate) scrubber: Option<Arc<Scrubber>>,
    /// Placeholders of secrets in the message that the user chose to send as they are, one by
    /// one, for this message only.
    pub(crate) send_anyway: Vec<String>,
    /// Whether the message holds lines shared from the terminal.
    pub(crate) shared: bool,
    /// The user's and the project's slash commands, read when Nixxa starts.
    pub(crate) commands: crate::commands::Commands,
    /// The skills of this session, for `/skills` to list and approve (Stage 12).
    pub(crate) skills: Option<Arc<nixxa_knowledge::Skills>>,
    /// A project command waiting for the user's first yes, with its arguments.
    pending_command: Option<(crate::commands::Template, String)>,
    /// A project skill waiting for the user's yes, after it was shown.
    pending_skill: Option<String>,
    /// Project commands the user approved this session.
    approved_commands: std::collections::HashSet<PathBuf>,
}

impl App {
    pub(crate) fn new(color: bool) -> Self {
        Self {
            color,
            session: None,
            account: None,
            brain: None,
            sandbox: None,
            sources: Vec::new(),
            mode: ApprovalMode::Ask,
            start_mode: ApprovalMode::Ask,
            auto: AutoApprove::default(),
            confirm_auto_until: None,
            here: false,
            cost_micro_usd: 0,
            cost_unknown: false,
            budget_left: None,
            conversation: Vec::new(),
            streaming: None,
            queued: VecDeque::new(),
            activity: Vec::new(),
            selected: None,
            expanded: std::collections::BTreeSet::new(),
            reveal: false,
            scroll_back: 0,
            seen_lines: 0,
            input: String::new(),
            selected_hint: 0,
            hints_hidden: false,
            files: None,
            mention_root: None,
            focus: Focus::Input,
            approvals: VecDeque::new(),
            approval_choice: 0,
            plan: None,
            checks: None,
            checks_status: None,
            update: None,
            busy: false,
            spinner: 0,
            turn_started: None,
            reasoning: String::new(),
            reasoning_now: false,
            thinking_open: false,
            thinking_row: None,
            sidebar: false,
            tokens: TokenMeter::default(),
            mcp: Vec::new(),
            notice: None,
            ended: false,
            last_ctrl_c: None,
            auto_again: false,
            confirm_close_until: None,
            setup: None,
            setup_available: false,
            place: None,
            directory: String::new(),
            root: PathBuf::new(),
            sessions: None,
            replay: None,
            accounts: None,
            profile: None,
            network: NetworkPanel::default(),
            policy: PolicyView::default(),
            knowledge: None,
            mcp_view: None,
            worktrees: None,
            knowledge_sources: None,
            knowledge_details: std::collections::HashMap::new(),
            terminal: TerminalPane::default(),
            happenings: Vec::new(),
            notifications: Notifications::new(Channels::default(), Instant::now()),
            woken: false,
            checkpoints: Checkpoints::default(),
            undo: None,
            scrubber: None,
            send_anyway: Vec::new(),
            shared: false,
            commands: crate::commands::Commands::default(),
            skills: None,
            pending_command: None,
            pending_skill: None,
            approved_commands: std::collections::HashSet::new(),
        }
    }

    /// The secrets in the message being written, with what will replace each (D-077).
    pub(crate) fn input_secrets(&self) -> Vec<Found> {
        self.scrubber.as_ref().map_or_else(Vec::new, |scrubber| scrubber.find(&self.input))
    }

    /// The host terminal window gained or lost focus.
    pub(crate) fn focus_changed(&mut self, focused: bool) {
        self.notifications.focus(focused);
    }

    /// Bells and desktop notifications to deliver now.
    pub(crate) fn take_alerts(&mut self) -> Vec<Alert> {
        self.notifications.take_alerts()
    }

    /// Something finished: the badge counts it; if the user is away, it alerts them.
    fn finished(&mut self, what: Finished) {
        let in_terminal = self.typing_in_terminal();
        self.notifications.finished(&what, Instant::now(), in_terminal);
    }

    /// Asks where the agent should work. The places in `blocked` are shown with the reason and
    /// can't be picked.
    pub(crate) fn ask_place(&mut self, blocked: Vec<(Place, String)>) {
        self.place = Some(PlacePicker::new(blocked));
    }

    /// Moves the spinner by the message box one step; the terminal loop's tick calls it while
    /// a turn runs, and the draw shows the step (#4).
    pub(crate) fn spin(&mut self) {
        self.spinner = self.spinner.wrapping_add(1);
    }

    /// The collapsed thinking line under the chat while a turn waits on the model - no answer
    /// text yet, no approval waiting - as `+ Thinking... 12s` (D-197): the dots move with the
    /// spinner and the seconds count from the turn's start. None when there is nothing to show.
    pub(crate) fn thinking_line(&self, now: Instant) -> Option<String> {
        let waiting = self.approvals.front().is_some_and(|prompt| !prompt.is_abandoned());
        // A running action isn't the model thinking: the activity line is the sign then.
        let running = self.activity.iter().any(|activity| activity.state == ActivityState::Running);
        // Blank text isn't an answer yet, and a model may reason again after some of it (D-204).
        let answering = !self.reasoning_now && self.streaming.as_ref().is_some_and(|text| !text.trim().is_empty());
        if !self.busy || waiting || running || answering {
            return None;
        }
        let started = self.turn_started?;
        let seconds = now.saturating_duration_since(started).as_secs();
        let sign = if self.thinking_open { "-" } else { "+" };
        Some(format!("{sign} Thinking{} {seconds}s", thinking_dots(self.spinner)))
    }

    /// Expands or folds the thinking line, to read the reasoning streamed so far (`ctrl+x`, or
    /// a click on its row, D-198).
    pub(crate) fn fold_thinking(&mut self) {
        self.thinking_open = !self.thinking_open;
    }

    /// A left click at `row`: on the thinking line it expands or folds it; anywhere else, or
    /// under a view or the terminal, it is not acted on.
    pub(crate) fn click(&mut self, row: u16) {
        if self.covered() || self.thinking_row != Some(row) {
            return;
        }
        self.fold_thinking();
    }

    /// Whether a view or the terminal covers the transcript.
    fn covered(&self) -> bool {
        self.terminal.shown
            || self.plan.is_some()
            || self.replay.is_some()
            || self.sessions.is_some()
            || self.profile.is_some()
            || self.accounts.is_some()
            || self.network.open
            || self.policy.open
            || self.knowledge.is_some()
            || self.mcp_view.is_some()
            || self.worktrees.is_some()
            || self.undo.is_some()
            || self.setup.is_some()
            || self.place.is_some()
    }

    /// Whether `ctrl-w` may close this tab now: a busy tab needs a second press within
    /// [`CONFIRM_AUTO_WINDOW`], since its turn is interrupted and its sandbox goes.
    pub(crate) fn may_close_tab(&mut self, now: Instant) -> bool {
        if !self.busy {
            return true;
        }
        if self.confirm_close_until.is_some_and(|until| now < until) {
            return true;
        }
        self.confirm_close_until = Some(now + CONFIRM_AUTO_WINDOW);
        self.notice = Some("This tab is busy: press ctrl-w again to close it (its turn is interrupted).".into());
        false
    }

    /// Whether a second shift-tab now would switch to Auto in This directory.
    pub(crate) fn confirming_auto(&self, now: Instant) -> bool {
        self.confirm_auto_until.is_some_and(|until| now < until)
    }

    /// Shift-tab: Ask → Plan → Auto → Ask. In This directory, switching to Auto takes a second
    /// press within [`CONFIRM_AUTO_WINDOW`]. LOCKED (Stage 14) is a mode the user can't leave
    /// this way.
    pub(crate) fn toggle_mode(&mut self, now: Instant) {
        self.auto_again = false;
        let next = match self.mode {
            ApprovalMode::Ask => ApprovalMode::Plan,
            ApprovalMode::Plan => ApprovalMode::Auto,
            ApprovalMode::Auto => ApprovalMode::Ask,
            ApprovalMode::Locked => {
                self.notice = Some("LOCKED can't be changed here.".into());
                return;
            }
        };
        if next == ApprovalMode::Auto && self.here && !self.confirming_auto(now) {
            self.confirm_auto_until = Some(now + CONFIRM_AUTO_WINDOW);
            self.notice = Some("Auto in your real files, without isolation? Press shift-tab again to confirm.".into());
            return;
        }
        self.enter_mode(next);
    }

    /// `m`: Ask → Plan → Auto → LOCKED → Ask (Stage 14). Unlike shift-tab, it enters and
    /// leaves LOCKED; it is the mode key when the input isn't where the keys go. In This
    /// directory, Auto takes a second press within [`CONFIRM_AUTO_WINDOW`], as with shift-tab.
    pub(crate) fn cycle_mode(&mut self, now: Instant) -> Vec<Effect> {
        let next = match self.mode {
            ApprovalMode::Ask => ApprovalMode::Plan,
            ApprovalMode::Plan => ApprovalMode::Auto,
            ApprovalMode::Auto => ApprovalMode::Locked,
            ApprovalMode::Locked => ApprovalMode::Ask,
        };
        if next == ApprovalMode::Auto && self.here && !self.confirming_auto(now) {
            self.confirm_auto_until = Some(now + CONFIRM_AUTO_WINDOW);
            self.notice = Some("Auto in your real files, without isolation? Press m again to confirm.".into());
            return Vec::new();
        }
        self.enter_mode(next);
        vec![Effect::Send(nixxa_controller::Command::Mode(next))]
    }

    /// Enters `mode` and says what it means; Auto also approves any prompt already open.
    fn enter_mode(&mut self, mode: ApprovalMode) {
        self.set_mode(mode);
        match mode {
            ApprovalMode::Ask => self.notice = Some("Ask mode: every action asks first.".into()),
            ApprovalMode::Plan => {
                self.notice = Some(
                    "Plan mode: the agent only reads, then proposes one plan for you to approve. shift-tab: Auto."
                        .into(),
                );
            }
            ApprovalMode::Auto => {
                self.notice = Some("Auto mode: actions run without asking. shift-tab goes back to Ask.".into());
                while let Some(prompt) = self.approvals.pop_front() {
                    let id = prompt.request.id.clone();
                    prompt.answer(Verdict::Allow);
                    self.auto_approved(&id);
                }
            }
            ApprovalMode::Locked => {
                self.notice = Some("LOCKED mode: the agent may only talk and read. m changes mode.".into());
                // A prompt still open was asked before LOCKED: it is refused now, not left to a y.
                while let Some(prompt) = self.approvals.pop_front() {
                    prompt.answer(Verdict::Deny(
                        "LOCKED mode: only talking and reading are allowed; press m to change mode".into(),
                    ));
                }
            }
        }
    }

    fn set_mode(&mut self, mode: ApprovalMode) {
        self.mode = mode;
        self.auto.set(mode == ApprovalMode::Auto);
        self.confirm_auto_until = None;
    }

    /// Marks an action as approved by Auto mode.
    pub(crate) fn auto_approved(&mut self, id: &nixxa_contracts::ActionId) {
        if let Some(line) = self.activity.iter_mut().rev().find(|a| &a.request.id == id) {
            line.auto_approved = true;
        }
    }

    /// Opens the setup screen at its first step.
    pub(crate) fn open_setup(&mut self, first_run: bool) {
        self.setup = Some(Setup::new(first_run));
    }

    /// An account was set up and saved, or why not.
    pub(crate) fn account_saved(&mut self, result: &Result<AccountInfo, String>) {
        match result {
            Ok(info) => {
                self.setup = None;
                match info.method {
                    AuthMethod::SignIn => {
                        let hint = info.hint.as_ref().map(|h| format!(" (…{h})")).unwrap_or_default();
                        if info.account.provider.as_str() == crate::wiring::OPENROUTER {
                            self.note(format!(
                                "Signed in: the OpenRouter key{hint} is saved for {} in the OS keychain. \
                                 Nixxa can't revoke it for you; to revoke it, delete it at {KEYS_PAGE}.",
                                info.account
                            ));
                        } else {
                            self.note(format!(
                                "Signed in{hint} for {}: the token is saved in the OS keychain and renewed there.",
                                info.account
                            ));
                        }
                    }
                    AuthMethod::Local => {
                        let url = info.hint.as_deref().unwrap_or("the local server");
                        self.note(format!("Saved {} ({url}).", info.account));
                    }
                    _ => {
                        let hint = info.hint.as_ref().map(|h| format!(" (…{h})")).unwrap_or_default();
                        self.note(format!("Saved the API key{hint} for {} in the OS keychain.", info.account));
                    }
                }
            }
            Err(message) => {
                if let Some(setup) = self.setup.as_mut() {
                    setup.failed(message);
                }
            }
        }
    }

    /// The local server's models arrived (or why not).
    pub(crate) fn models_listed(&mut self, result: Result<Vec<ModelInfo>, String>) {
        if let Some(setup) = self.setup.as_mut() {
            setup.models_listed(result);
        }
    }

    /// Pasted text (bracketed paste): into the setup screen when it is open, the terminal while
    /// the user types in it, else the input.
    pub(crate) fn paste(&mut self, text: &str) -> Vec<Effect> {
        if self.place.is_some() {
            return Vec::new();
        }
        if let Some(setup) = self.setup.as_mut() {
            setup.paste(text);
        } else if self.typing_in_terminal() {
            if self.terminal.state == terminal::State::Open {
                return vec![Effect::TerminalInput(self.terminal.paste_bytes(text))];
            }
        } else if self.approvals.is_empty() && self.focus == Focus::Input {
            self.input.push_str(&text.replace("\r\n", "\n").replace('\r', "\n"));
        }
        Vec::new()
    }

    /// Whether keys go to the terminal's shell.
    pub(crate) fn typing_in_terminal(&self) -> bool {
        self.focus == Focus::Terminal && self.terminal.shown && self.terminal.typing
    }

    /// `ctrl+t`: shows the terminal (opening one if none is running) and types into it, or puts
    /// the details pane back. The terminal keeps running while hidden.
    fn toggle_terminal(&mut self) -> Vec<Effect> {
        if self.terminal.shown {
            self.terminal.shown = false;
            self.terminal.share = None;
            if self.focus == Focus::Terminal {
                self.focus = Focus::Input;
            }
            // The next ctrl+t opens a new one.
            if matches!(self.terminal.state, terminal::State::Ended(_)) {
                self.terminal.state = terminal::State::Closed;
            }
            return Vec::new();
        }
        self.terminal.shown = true;
        self.focus = Focus::Terminal;
        self.terminal.scroll_to_bottom();
        if self.terminal.is_live() {
            self.terminal.typing = self.terminal.state == terminal::State::Open;
            return Vec::new();
        }
        self.terminal.typing = true;
        vec![Effect::OpenTerminal(self.terminal.opening())]
    }

    /// The terminal opened, or why not (said, never worked around: D-051).
    pub(crate) fn terminal_opened(&mut self, result: Result<(), String>) -> Vec<Effect> {
        match result {
            Ok(()) => {
                self.terminal.opened();
                let place = if self.here { "in this directory" } else { "in the sandbox" };
                vec![Effect::Send(Command::Note(format!(
                    "The user opened a terminal {place}: their own shell, in the same place as your commands. \
                     You don't see it unless they share part of it."
                )))]
            }
            Err(why) => {
                self.terminal.ended(format!("it couldn't open: {why}"));
                self.notice = Some(format!("The terminal couldn't open: {why}"));
                Vec::new()
            }
        }
    }

    /// Output from the terminal's shell.
    pub(crate) fn terminal_output(&mut self, bytes: &[u8]) {
        self.terminal.feed(bytes);
    }

    /// The terminal ended. Recorded in the session (that it closed, never what was in it).
    pub(crate) fn terminal_closed(&mut self, reason: String) -> Vec<Effect> {
        let was_open = self.terminal.state == terminal::State::Open;
        self.terminal.ended(reason.clone());
        if was_open {
            self.notice = Some(format!("The terminal closed: {reason}. ctrl+t hides it; then ctrl+t opens a new one."));
            vec![Effect::Send(Command::Note(format!("The user's terminal closed ({reason}).")))]
        } else {
            Vec::new()
        }
    }

    /// The terminal pane's own keys (focused, not typing).
    fn terminal_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        match self.terminal.pane_key(key) {
            PaneKey::Send(bytes) => vec![Effect::TerminalInput(bytes)],
            PaneKey::Share(text) => {
                if !self.input.is_empty() && !self.input.ends_with('\n') {
                    self.input.push('\n');
                }
                self.input.push_str(&text);
                self.shared = true;
                // The terminal fills the screen: it steps aside for the message.
                self.terminal.shown = false;
                self.focus = Focus::Input;
                self.notice =
                    Some("The terminal's lines are in your message: edit it as you like; enter sends it.".into());
                Vec::new()
            }
            PaneKey::Nothing | PaneKey::NotMine => Vec::new(),
        }
    }

    /// Whether an approval waits for the user: the spinner rests then, since the turn isn't
    /// moving on its own.
    pub(crate) fn awaiting_approval(&mut self) -> bool {
        self.approval().is_some()
    }

    /// The approval prompt on screen, if any.
    pub(crate) fn approval(&mut self) -> Option<&PendingApproval> {
        self.approvals.retain(|prompt| !prompt.is_abandoned());
        self.approvals.front()
    }

    /// A plan waits for the user: the plan view opens.
    pub(crate) fn ask_plan(&mut self, prompt: PendingPlanApproval) {
        let view = PlanView::new(prompt.plan.clone());
        self.plan = Some((prompt, view));
    }

    /// The checks found for this project, and whether the user confirmed them (D-085). Said once
    /// when found, again when they change.
    pub(crate) fn checks_found(&mut self, found: Option<crate::checks::Checks>, confirmed: bool) -> Vec<Effect> {
        let before = self.checks.as_ref().map(|(checks, ok)| (checks.fingerprint.clone(), *ok));
        let now = found.as_ref().map(|checks| (checks.fingerprint.clone(), confirmed));
        if before == now {
            return Vec::new();
        }
        let was_known = self.checks.is_some();
        self.checks = found.clone().map(|checks| (checks, confirmed));
        let Some(checks) = found else {
            return if was_known { vec![Effect::Send(Command::Checks(Vec::new()))] } else { Vec::new() };
        };
        let list = checks.commands.join(", ");
        if confirmed {
            self.note(format!(
                "The project's checks ({list}, from {}) run after every turn that changes files.",
                checks.from
            ));
            return vec![Effect::Send(Command::Checks(checks.commands))];
        }
        let real = if self.here { " In This directory they run on your real machine." } else { "" };
        let changed = if was_known { "The project's checks changed" } else { "This project has checks" };
        self.note(format!(
            "{changed}: {list} (from {}). They would run after every turn that changes files, without asking each \
             time, so they run only once you confirm them: ctrl+p, then c.{real}",
            checks.from
        ));
        vec![Effect::Send(Command::Checks(Vec::new()))]
    }

    /// The user confirmed the checks, and the confirmation was kept (or not).
    pub(crate) fn checks_confirmed(&mut self, result: Result<(), String>) -> Vec<Effect> {
        let Some((checks, confirmed)) = self.checks.as_mut() else { return Vec::new() };
        match result {
            Ok(()) => {
                *confirmed = true;
                let commands = checks.commands.clone();
                self.note(format!(
                    "Checks confirmed: {} run after every turn that changes files.",
                    commands.join(", ")
                ));
                vec![Effect::Send(Command::Checks(commands))]
            }
            Err(why) => {
                self.note(format!("The checks couldn't be confirmed ({why}): they don't run."));
                Vec::new()
            }
        }
    }

    /// The stored sessions arrived for the session list.
    pub(crate) fn sessions_listed(&mut self, result: Result<Vec<nixxa_contracts::SessionInfo>, String>) {
        if let Some(list) = self.sessions.as_mut() {
            list.listed(result);
        }
    }

    /// Transcript matches arrived for the session list.
    pub(crate) fn sessions_found(&mut self, query: &str, result: Result<Vec<nixxa_contracts::SearchHit>, String>) {
        if let Some(list) = self.sessions.as_mut() {
            list.found(query, result);
        }
    }

    /// Another session is about to be shown: forget everything about the one on screen. Notes
    /// from the harness go too; the resumed session's own history replaces them.
    pub(crate) fn start_over(&mut self) {
        self.session = None;
        self.conversation.clear();
        self.streaming = None;
        self.queued.clear();
        self.activity.clear();
        self.happenings.clear();
        self.woken = false;
        self.selected = None;
        self.expanded.clear();
        self.scroll_back = 0;
        self.seen_lines = 0;
        // Each session starts in the configured mode, a resumed one too (D-163).
        self.set_mode(self.start_mode);
        self.approvals.clear();
        self.pending_command = None;
        self.pending_skill = None;
        self.approved_commands.clear();
        self.skills = None;
        // The sources (and the panel over them, D-148) are the last session's: the next one
        // reports its own.
        self.sources.clear();
        self.knowledge = None;
        self.mcp_view = None;
        self.knowledge_sources = None;
        self.knowledge_details.clear();
        self.worktrees = None;
        self.auto_again = false;
        self.busy = false;
        self.turn_started = None;
        self.reasoning.clear();
        self.reasoning_now = false;
        self.thinking_open = false;
        self.thinking_row = None;
        // The tokens and the cost are the session's: a new one counts from zero (the last
        // step's input included), and its MCP servers come with its own sources.
        self.tokens = TokenMeter::default();
        self.cost_micro_usd = 0;
        self.cost_unknown = false;
        self.mcp.clear();
        self.ended = false;
    }

    /// A newer release is out (D-189): the status line shows it, and the conversation says how
    /// to update, once.
    pub(crate) fn update_available(&mut self, release: crate::update::Release) {
        if self.update.as_ref().is_some_and(|known| known.version == release.version) {
            return;
        }
        self.note(crate::update::notice(&release));
        self.update = Some(release);
    }

    /// Adds a note from the harness itself to the conversation.
    pub(crate) fn note(&mut self, text: impl Into<String>) {
        self.conversation.push(Entry { speaker: Speaker::System, text: text.into() });
    }

    /// Whether this session is still new: nothing said or being written, nothing running, no
    /// action yet. Notes (startup warnings, errors) don't count - they are shown on the landing
    /// itself - and neither does what is being typed: the landing gives way to the first
    /// message, not the first key.
    pub(crate) fn landing(&self) -> bool {
        self.conversation.iter().all(|entry| entry.speaker == Speaker::System)
            && self.streaming.is_none()
            && self.queued.is_empty()
            && self.activity.is_empty()
            && self.happenings.is_empty()
            && !self.busy
            && !self.ended
    }

    /// A short name for this tab in the tab bar: its first request, else its session, else
    /// "new". Safe to draw as it is.
    pub(crate) fn tab_title(&self) -> String {
        let first = self
            .conversation
            .iter()
            .find(|entry| entry.speaker == Speaker::User)
            .map(|entry| entry.text.lines().next().unwrap_or("").trim())
            .filter(|line| !line.is_empty());
        match first {
            Some(line) => {
                let line = if line.chars().count() > 40 {
                    format!("{}…", line.chars().take(40).collect::<String>())
                } else {
                    line.to_string()
                };
                crate::safe::line(&line)
            }
            None => match &self.session {
                Some(id) => crate::safe::line(id.as_str()),
                None => "new".into(),
            },
        }
    }

    /// Queues an approval prompt, its choice starting on deny: a reflexive Enter never allows
    /// an action, only a deliberate `y` or an arrow then Enter does.
    pub(crate) fn ask(&mut self, prompt: PendingApproval) {
        self.approval_choice = 1;
        self.approvals.push_back(prompt);
    }

    /// The mode sessions in this tab start in (D-163), entered now. Said by the harness, which
    /// read it from the config; the controller is sent the same mode before its first turn.
    pub(crate) fn start_in(&mut self, mode: ApprovalMode) {
        self.start_mode = mode;
        self.set_mode(mode);
    }

    /// A happening, placed where it happened in the transcript.
    fn happened(&mut self, happening: Happening) {
        let at = Mark { message: self.conversation.len(), action: self.activity.len() };
        self.happenings.push((at, happening));
    }

    /// `ctrl+o`: shows the chosen action's output under its line, or folds it (D-164).
    fn toggle_output(&mut self) {
        let Some(action) = self.selected() else { return };
        if !self.expanded.remove(&action) {
            self.expanded.insert(action);
        }
        self.reveal = true;
    }

    /// Whether the user chose an action in the transcript (else `ctrl+o` takes the newest).
    pub(crate) fn selected_explicitly(&self) -> bool {
        self.selected.is_some()
    }

    /// The index of the selected activity line.
    pub(crate) fn selected(&self) -> Option<usize> {
        self.selected.or_else(|| self.activity.len().checked_sub(1))
    }

    /// Applies one controller event.
    pub(crate) fn apply(&mut self, event: Event) {
        match event {
            Event::SessionStarted { session, account, brain } => {
                self.session = Some(session);
                self.account = Some(account);
                self.brain = Some(brain);
            }
            Event::SandboxStatus { capabilities } => self.sandbox = Some(capabilities),
            Event::SourceStatus { source } => match self.sources.iter_mut().find(|s| s.id == source.id) {
                Some(existing) => *existing = source,
                None => self.sources.push(source),
            },
            Event::ModeChanged { mode } => self.mode = mode,
            Event::AccountChanged { account, brain } => {
                if let Some(view) = self.accounts.as_mut() {
                    view.in_use = Some(account.clone());
                    view.pending = None;
                }
                self.brain = Some(brain);
                self.account = Some(account);
            }
            Event::TurnStarted { .. } => {
                self.close_undo("a turn started while /undo was open: open it again once it is over");
                self.busy = true;
                self.spinner = 0;
                self.turn_started = Some(Instant::now());
                self.reasoning.clear();
                self.reasoning_now = false;
                self.thinking_open = false;
                self.thinking_row = None;
                self.streaming = None;
                self.scroll_back = 0;
            }
            Event::TextDelta { text, .. } => {
                self.reasoning_now &= text.trim().is_empty();
                self.streaming.get_or_insert_with(String::new).push_str(&text);
            }
            // The model's reasoning, shown on the thinking line while it works (D-198).
            Event::ReasoningDelta { text, .. } => {
                // Reasoning after an answer or an action is a new thought: a paragraph of its own.
                if !self.reasoning_now && !self.reasoning.is_empty() {
                    self.reasoning.push_str("\n\n");
                }
                self.reasoning_now = true;
                self.reasoning.push_str(&text);
            }
            // A stored plan, shown when a session is resumed (a live one comes as PlanProposed).
            Event::Message { message: nixxa_contracts::Message { content: Content::Plan { plan }, .. }, .. } => {
                let steps = plan.steps.len();
                self.happened(Happening::Plan { summary: plan.summary, steps });
            }
            Event::Message { message, .. } => {
                let Content::Text { text } = message.content else { return };
                let speaker = match message.role {
                    Role::User => {
                        // Its turn started: it is no longer waiting.
                        if self.queued.front() == Some(&text) {
                            self.queued.pop_front();
                        }
                        Speaker::User
                    }
                    Role::Agent => {
                        // The final message replaces whatever was streamed for it.
                        self.streaming = None;
                        Speaker::Agent
                    }
                    Role::System => Speaker::System,
                    Role::Observation => return,
                };
                self.conversation.push(Entry { speaker, text });
            }
            Event::ActionProposed { request, .. } => {
                self.reasoning_now = false;
                self.activity.push(Activity {
                    at: self.conversation.len(),
                    request,
                    state: ActivityState::Proposed,
                    observation: None,
                    auto_approved: false,
                });
            }
            Event::ApprovalNeeded { request, .. } => self.set_state(&request.id, ActivityState::Asking),
            Event::ActionStarted { action_id, .. } => self.set_state(&action_id, ActivityState::Running),
            Event::ActionFinished { observation, .. } => {
                let state = match observation.outcome {
                    Outcome::Denied { .. } => ActivityState::Denied,
                    Outcome::Failed { .. } => ActivityState::Failed,
                    _ => ActivityState::Done,
                };
                if let Some(activity) = self.activity.iter_mut().rev().find(|a| a.request.id == observation.action_id) {
                    activity.state = state;
                    activity.observation = Some(observation);
                }
            }
            // A cost the provider didn't give is never counted as nothing: the total says so.
            Event::Usage { usage, .. } => {
                self.tokens.input += usage.input_tokens;
                self.tokens.output += usage.output_tokens;
                self.tokens.cached += usage.cached_tokens;
                self.tokens.last_input = usage.input_tokens;
                match usage.cost_micro_usd {
                    Some(cost) => self.cost_micro_usd += cost,
                    None => self.cost_unknown = true,
                }
            }
            // A model on the user's own server costs nothing, even for a step cut short (D-112).
            Event::UsageUnknown { account } => self.cost_unknown |= account.provider.as_str() != crate::wiring::LOCAL,
            // What is left of the configured budgets, for the status bar (Stage 14).
            Event::Budget { left } => self.budget_left = Some(left),
            Event::Error { turn, message } => {
                // A turn that failed (or was refused) leaves no half-written answer behind.
                if turn.is_some() {
                    self.streaming = None;
                    self.turn_started = None;
                    self.reasoning.clear();
                    self.reasoning_now = false;
                    self.thinking_open = false;
                    self.thinking_row = None;
                }
                self.conversation.push(Entry { speaker: Speaker::Error, text: message });
            }
            Event::JobFinished { job, command, exit_code, status, .. } => {
                let what = Finished::Job { job: job.to_string(), exit_code, command: command.clone() };
                self.happened(Happening::JobEnded { job, command, exit_code, status });
                self.finished(what);
            }
            Event::WakeUp { jobs, .. } => {
                self.woken = true;
                self.happened(Happening::WakeUp { jobs });
            }
            Event::TurnDone { .. } => {
                let woken = std::mem::take(&mut self.woken);
                self.finished(Finished::Turn { woken });
                self.busy = false;
                self.turn_started = None;
                self.reasoning.clear();
                self.reasoning_now = false;
                self.thinking_open = false;
                self.thinking_row = None;
                // Text streamed by a turn that never finished its message (interrupt, error).
                if let Some(text) = self.streaming.take().filter(|t| !t.is_empty()) {
                    self.conversation.push(Entry { speaker: Speaker::Agent, text });
                }
            }
            Event::Checkpoint { turn, checkpoint, before } => {
                let label = self.checkpoint_label(&turn, before.as_ref());
                self.checkpoints.taken(checkpoint, label);
                self.close_undo("the workspace changed while /undo was open: open it again");
            }
            Event::NotUndoable { turn, before, reason } => {
                let label = self.checkpoint_label(&turn, before.as_ref());
                self.checkpoints.missing(label.clone(), reason.clone());
                self.happened(Happening::NotUndoable { label, reason });
            }
            Event::Restored { checkpoint, undone } => {
                let label = self
                    .checkpoints
                    .choices()
                    .into_iter()
                    .find(|choice| choice.id == checkpoint)
                    .map_or_else(|| "at a checkpoint".to_string(), |choice| choice.label);
                let paths = undone.changes.len();
                let text = format!(
                    "Undone: the workspace is back as it was {label}. {paths} path{} went back; the agent is told.",
                    if paths == 1 { "" } else { "s" }
                );
                self.conversation.push(Entry { speaker: Speaker::System, text });
                self.undo = None;
            }
            Event::SecretRedacted { kind, source, placeholder, sent, .. } => {
                let from = redaction_from(&source);
                let text = if sent {
                    format!(
                        "Sent a {kind} in {from} as it is, as you chose: the agent has the value; the session's record \
                         keeps {placeholder}."
                    )
                } else {
                    format!("Redacted a {kind} in {from}: the agent sees {placeholder} instead.")
                };
                self.conversation.push(Entry { speaker: Speaker::System, text });
            }
            Event::SessionEnded { .. } => self.ended = true,
            Event::PlanProposed { plan, .. } => {
                let steps = plan.steps.len();
                self.happened(Happening::Plan { summary: plan.summary, steps });
            }
            Event::PlanStepStarted { .. } => {}
            Event::PlanEnded { outcome, .. } => {
                let ok = matches!(outcome, PlanOutcome::Finished);
                let (what, how) = plan_words(&outcome);
                self.happened(Happening::PlanEnded { what, how, ok });
                if !matches!(outcome, PlanOutcome::Invalid { .. } | PlanOutcome::Feedback) {
                    self.finished(Finished::Plan { finished: ok });
                }
            }
            Event::CheckRun { turn, command, exit_code, duration_ms, output } => {
                let request = ActionRequest {
                    id: nixxa_contracts::ActionId::new(format!("check-{turn}-{}", self.activity.len())),
                    action: Action::Sandbox {
                        action: SandboxAction::Exec { command, cwd: None, timeout_ms: None, background: false },
                    },
                    reason: Some("one of the project's checks".into()),
                };
                let outcome = Outcome::Exec { exit_code, stdout: output, stderr: String::new() };
                let mut observation = Observation::new(request.id.clone(), outcome);
                observation.duration_ms = duration_ms;
                let state = if exit_code == Some(0) { ActivityState::Done } else { ActivityState::Failed };
                self.activity.push(Activity {
                    at: self.conversation.len(),
                    request,
                    state,
                    observation: Some(observation),
                    auto_approved: false,
                });
                self.checks_status = Some(("checks: running".into(), true));
            }
            Event::ChecksEnded { outcome, .. } => {
                let (status, ok, text) = match &outcome {
                    ChecksOutcome::Green => ("checks: green".to_string(), true, "the checks pass".to_string()),
                    ChecksOutcome::Fixing { failing, left } => (
                        format!("checks: fixing ({left} left)"),
                        false,
                        format!("{} failing: the agent gets a turn to fix them", failing.len()),
                    ),
                    ChecksOutcome::StillFailing { failing, why } => {
                        ("checks: failing".to_string(), false, format!("{} still failing: {why}", failing.len()))
                    }
                };
                self.happened(Happening::Checks { text, ok });
                if !matches!(outcome, ChecksOutcome::Fixing { .. }) {
                    self.finished(Finished::Checks { green: ok });
                }
                self.checks_status = Some((status, ok));
            }
        }
    }

    /// What a checkpoint comes before, in words: an action, the start of a turn, or an undo.
    fn checkpoint_label(&self, turn: &nixxa_contracts::TurnId, before: Option<&nixxa_contracts::ActionId>) -> String {
        if let Some(id) = before {
            return match self.activity.iter().rev().find(|a| &a.request.id == id) {
                Some(activity) => {
                    let (kind, target) = crate::ui::describe(&activity.request);
                    format!("before `{kind} {}`", crate::ui::truncate(&target, 60))
                }
                None => format!("before action {id}"),
            };
        }
        if turn.as_str().starts_with("undo-") {
            return "before the last undo".to_string();
        }
        if self.woken {
            return "at the start of a turn the agent was woken for".to_string();
        }
        match self.conversation.iter().rev().find(|entry| entry.speaker == Speaker::User) {
            Some(entry) => format!("at the start of the turn for \"{}\"", crate::ui::truncate(&entry.text, 40)),
            None => "at the start of a turn".to_string(),
        }
    }

    /// `/index`: has CodeGraph build or refresh its index of the workspace, between turns.
    fn index_workspace(&mut self) -> Vec<Effect> {
        if self.busy {
            self.notice =
                Some("/index works between turns: wait for this one to finish, or stop it with ctrl-c".into());
            return Vec::new();
        }
        self.notice = Some(
            "Indexing this workspace with CodeGraph: it can take a while, and the agent waits until it is done.".into(),
        );
        vec![Effect::Index(nixxa_contracts::SourceId::new("codegraph"))]
    }

    /// Opens the undo view, or says why it can't open.
    fn open_undo(&mut self) -> Vec<Effect> {
        if self.busy {
            self.notice = Some("/undo works between turns: wait for this one to finish, or stop it with ctrl-c".into());
            return Vec::new();
        }
        if !self.sandbox.as_ref().is_some_and(|caps| caps.checkpoints) {
            self.notice = Some("this place keeps no checkpoints, so there is nothing to undo".into());
            return Vec::new();
        }
        let choices = self.checkpoints.choices();
        if choices.is_empty() {
            self.notice = Some("nothing to undo yet: no checkpoint has been taken".into());
            return Vec::new();
        }
        let view = UndoView::new(choices, self.checkpoints.newest().cloned());
        let first = view.chosen().id.clone();
        self.undo = Some(view);
        vec![Effect::UndoDiff(first)]
    }

    fn close_undo(&mut self, why: &str) {
        if self.undo.take().is_some() {
            self.notice = Some(why.into());
        }
    }

    fn undo_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(view) = self.undo.as_mut() else { return Vec::new() };
        match view.key(key) {
            ViewKey::Nothing => Vec::new(),
            ViewKey::Diff(id) => vec![Effect::UndoDiff(id)],
            ViewKey::Close => {
                self.undo = None;
                Vec::new()
            }
            ViewKey::Undo { to, seen } => {
                self.undo = None;
                self.notice = Some("undoing…".into());
                vec![Effect::Send(Command::Undo { to, seen })]
            }
        }
    }

    /// The diff the undo view asked for.
    pub(crate) fn undo_diff(
        &mut self,
        id: &nixxa_contracts::CheckpointId,
        result: Result<nixxa_contracts::WorkspaceDiff, String>,
    ) {
        if let Some(view) = self.undo.as_mut() {
            view.diff_ready(id, result);
        }
    }

    fn set_state(&mut self, id: &nixxa_contracts::ActionId, state: ActivityState) {
        if let Some(activity) = self.activity.iter_mut().rev().find(|a| &a.request.id == id) {
            activity.state = state;
        }
    }

    /// Handles one key press.
    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key.kind != KeyEventKind::Press {
            return Vec::new();
        }
        self.notifications.key(Instant::now());
        // Typing in the terminal: every key is the shell's (ctrl+c and ctrl+t too) but ctrl+],
        // which leaves it. Nothing typed there is approved or seen by the agent.
        if self.typing_in_terminal() && self.place.is_none() && self.setup.is_none() {
            self.last_ctrl_c = None;
            if terminal::is_leave(key) {
                self.terminal.typing = false;
                return Vec::new();
            }
            if self.terminal.state != terminal::State::Open {
                return Vec::new();
            }
            return self.terminal.key_bytes(key).map(|bytes| vec![Effect::TerminalInput(bytes)]).unwrap_or_default();
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return self.ctrl_c();
        }
        self.last_ctrl_c = None;
        // Another key in between cancels a pending Auto confirmation; the mode keys don't.
        let mode_key = key.code == KeyCode::BackTab
            || (key.code == KeyCode::Char('m') && key.modifiers.is_empty() && self.focus != Focus::Input);
        if !mode_key {
            self.confirm_auto_until = None;
        }
        if let Some(picker) = self.place.as_mut() {
            let chosen = picker.key(key);
            if chosen.is_some() {
                self.place = None;
            }
            return chosen.into_iter().collect();
        }
        if self.setup.is_some() {
            return self.setup_key(key);
        }
        if self.replay.is_some() {
            return self.replay_key(key);
        }
        if self.sessions.is_some() {
            return self.sessions_key(key);
        }
        if self.profile.is_some() {
            return self.profile_key(key);
        }
        if self.accounts.is_some() {
            return self.accounts_key(key);
        }
        if self.network.open {
            return self.network_key(key);
        }
        if self.policy.open {
            return self.policy_key(key);
        }
        if self.knowledge.is_some() {
            return self.knowledge_key(key);
        }
        if self.mcp_view.is_some() {
            return self.mcp_key(key);
        }
        if self.worktrees.is_some() {
            return self.worktrees_key(key);
        }
        if self.undo.is_some() {
            return self.undo_key(key);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('z') {
            return self.open_undo();
        }
        // Over an approval prompt too: the rule behind it may be the answer.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('p') {
            self.policy.open = true;
            return vec![Effect::ReadPolicy];
        }
        // Over an approval prompt too: turning a source off may be the answer.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('k') {
            self.open_knowledge();
            return Vec::new();
        }
        // Over an approval prompt too: the left pane is only shown or hidden.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('l') {
            self.sidebar = !self.sidebar;
            return Vec::new();
        }
        // Over an approval prompt too: what an agent did in its worktree may be the answer.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('r') {
            self.worktrees = Some(WorktreeView::default());
            return vec![Effect::ListWorktrees];
        }
        // Over an approval prompt too: allowing a host may be the answer to it.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('n') {
            self.network.open = true;
            self.network.error = None;
            return Vec::new();
        }
        // Over an approval prompt too: the terminal may be where the user checks before
        // answering. Its keys never answer the prompt.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('t') {
            return self.toggle_terminal();
        }
        // Over an approval prompt too: an earlier action's output may be the answer.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('o') {
            self.toggle_output();
            return Vec::new();
        }
        // Over an approval prompt too: it only expands or folds the model's reasoning (D-198).
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('x') {
            self.fold_thinking();
            return Vec::new();
        }
        if let Some((_, view)) = self.plan.as_mut() {
            if let Some(verdict) = view.key(key) {
                if let Some((prompt, _)) = self.plan.take() {
                    prompt.answer(verdict);
                }
            }
            return Vec::new();
        }
        // `m` cycles the mode, LOCKED included (Stage 14), unless the input is where the key
        // would be typed.
        if key.code == KeyCode::Char('m') && key.modifiers.is_empty() && self.focus != Focus::Input {
            return self.cycle_mode(Instant::now());
        }
        if self.approval().is_some() {
            if key.code == KeyCode::BackTab {
                self.toggle_mode(Instant::now());
                return vec![Effect::Send(nixxa_controller::Command::Mode(self.mode))];
            } else {
                self.answer_approval(key.code);
            }
            return Vec::new();
        }
        self.notice = None;
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('s') {
            self.sessions = Some(SessionList::new(&self.root, self.session.clone()));
            return vec![Effect::ListSessions];
        }
        match key.code {
            KeyCode::Tab if self.terminal.share.is_none() => {
                // Tab completes an open suggestion first, and moves focus only without one.
                if self.focus == Focus::Input {
                    if let Some(completion) = self.popup() {
                        self.complete_hint(&completion);
                        return Vec::new();
                    }
                }
                self.focus = self.focus.next();
            }
            KeyCode::BackTab => {
                self.toggle_mode(Instant::now());
                return vec![Effect::Send(nixxa_controller::Command::Mode(self.mode))];
            }
            _ => match self.focus {
                Focus::Input => return self.edit_input(key),
                Focus::Conversation => self.transcript_key(key.code),
                Focus::Terminal => return self.terminal_key(key),
            },
        }
        Vec::new()
    }

    fn setup_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(setup) = self.setup.as_mut() else { return Vec::new() };
        let outcome = setup.key(key);
        if outcome.close {
            self.setup = None;
        }
        outcome.effects
    }

    /// `/connect`: the accounts screen, to connect a provider (`a`) or switch, rename or remove
    /// an account.
    fn open_accounts(&mut self) -> Vec<Effect> {
        if !self.setup_available {
            self.notice = Some("Accounts can't be changed in this session (--fake).".into());
            return Vec::new();
        }
        self.accounts = Some(AccountsView::new(self.account.clone()));
        vec![Effect::ListAccounts]
    }

    /// `/model`: the model picker for the account this session thinks with.
    fn open_model_picker(&mut self) -> Vec<Effect> {
        if !self.setup_available {
            self.notice = Some("The model can't be changed in this session (--fake).".into());
            return Vec::new();
        }
        let Some(account) = self.account.clone() else {
            self.notice = Some("No account yet: connect a provider first with /connect.".into());
            return Vec::new();
        };
        self.accounts = Some(AccountsView::model_for(account.clone()));
        vec![Effect::ListAccounts, Effect::ListAccountModels(account)]
    }

    fn accounts_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(view) = self.accounts.as_mut() else { return Vec::new() };
        let effect = match view.key(key) {
            AccountsKey::Nothing => return Vec::new(),
            AccountsKey::Close => {
                self.accounts = None;
                return Vec::new();
            }
            AccountsKey::Add => {
                self.accounts = None;
                self.open_setup(false);
                return Vec::new();
            }
            AccountsKey::Switch(account) => {
                view.message = Some((format!("Switching to {account}…"), true));
                Effect::SwitchAccount(account)
            }
            AccountsKey::MakeDefault(account) => Effect::DefaultAccount(account),
            AccountsKey::Pin(account) => Effect::PinAccount(account),
            AccountsKey::Rename { account, label } => Effect::RenameAccount { account, label },
            AccountsKey::Remove(account) => Effect::RemoveAccount(account),
            AccountsKey::EditProfile(account) => Effect::LoadProfile(account),
            AccountsKey::ListModels(account) => Effect::ListAccountModels(account),
            AccountsKey::SaveModel { account, model } => Effect::SaveAccountModel { account, model },
        };
        vec![effect]
    }

    fn profile_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(view) = self.profile.as_mut() else { return Vec::new() };
        match view.key(key) {
            ProfileKey::Nothing => Vec::new(),
            ProfileKey::Close => {
                self.profile = None;
                Vec::new()
            }
            ProfileKey::Save(account, profile) => vec![Effect::SaveProfile { account, profile }],
        }
    }

    /// A local account's profile arrived for the profile screen, or why not.
    pub(crate) fn profile_loaded(&mut self, result: Result<crate::wiring::ProfileData, String>) {
        match result {
            Ok(data) => self.profile = Some(ProfileView::new(data)),
            Err(why) => {
                if let Some(view) = self.accounts.as_mut() {
                    view.message = Some((why, false));
                }
            }
        }
    }

    /// A profile was saved, or why not. The session using it thinks with it from the next turn:
    /// its brain is made again (a switch to the same account, D-104).
    pub(crate) fn profile_saved(&mut self, result: Result<AccountRef, String>) -> Vec<Effect> {
        match result {
            Ok(account) => {
                self.profile = None;
                let in_use = self.account.as_ref() == Some(&account);
                let said = if in_use {
                    format!("Saved the profile of {account}; the session uses it from the next turn.")
                } else {
                    format!("Saved the profile of {account}.")
                };
                let mut effects = self.accounts_changed(Ok(said));
                if in_use {
                    effects.push(Effect::SwitchAccount(account));
                }
                effects
            }
            Err(why) => {
                if let Some(view) = self.profile.as_mut() {
                    view.message = Some((why, false));
                }
                Vec::new()
            }
        }
    }

    /// The accounts arrived for the accounts screen, or why not.
    pub(crate) fn accounts_listed(&mut self, result: Result<crate::wiring::Overview, String>) {
        if let Some(view) = self.accounts.as_mut() {
            view.listed(result);
        }
    }

    /// An account's models arrived (or why not) for the accounts screen's model picker.
    pub(crate) fn account_models_listed(&mut self, account: &AccountRef, result: Result<Vec<ModelInfo>, String>) {
        if let Some(view) = self.accounts.as_mut() {
            view.models_arrived(account, result);
        }
    }

    /// An account's new model was saved (or why not). The session using it switches to it from
    /// the next turn on.
    pub(crate) fn account_model_saved(&mut self, result: Result<(AccountRef, String), String>) -> Vec<Effect> {
        match result {
            Ok((account, model)) => {
                if let Some(view) = self.accounts.as_mut() {
                    view.mode = crate::accounts_view::Mode::List;
                }
                let in_use = self.account.as_ref() == Some(&account);
                let said = if in_use {
                    format!("{account} now thinks with {model}; the session uses it from the next turn.")
                } else {
                    format!("{account} now thinks with {model}.")
                };
                // `/model` opened the picker alone: it closes once the model is saved.
                if self.accounts.as_ref().is_some_and(|view| view.only_model) {
                    self.accounts = None;
                    self.notice = Some(said);
                    return if in_use { vec![Effect::SwitchAccount(account)] } else { Vec::new() };
                }
                let mut effects = self.accounts_changed(Ok(said));
                if in_use {
                    effects.push(Effect::SwitchAccount(account));
                }
                effects
            }
            Err(why) => {
                if let Some(view) = self.accounts.as_mut() {
                    view.model_failed(why);
                }
                Vec::new()
            }
        }
    }

    /// The brain for the account switched to is ready and was sent to the session, or why not.
    /// It applies at once between turns, or when the running turn ends (D-104); until the
    /// session says it did (`AccountChanged`), the account counts as in use on the screen.
    pub(crate) fn switched(&mut self, result: Result<AccountRef, String>) -> Vec<Effect> {
        let result = result.map(|account| {
            let done = if self.busy {
                format!("The session switches to {account} when the running turn ends.")
            } else {
                format!("This session now uses {account}.")
            };
            if let Some(view) = self.accounts.as_mut() {
                view.pending = Some(account);
            }
            done
        });
        self.accounts_changed(result)
    }

    /// A change on the accounts screen was made (what it did) or not (why); the list is read
    /// again either way.
    pub(crate) fn accounts_changed(&mut self, result: Result<String, String>) -> Vec<Effect> {
        let Some(view) = self.accounts.as_mut() else { return Vec::new() };
        view.message = Some(match result {
            Ok(done) => (done, true),
            Err(why) => (why, false),
        });
        vec![Effect::ListAccounts]
    }

    fn sessions_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(list) = self.sessions.as_mut() else { return Vec::new() };
        match list.key(key) {
            ListKey::Nothing => Vec::new(),
            ListKey::Close => {
                self.sessions = None;
                Vec::new()
            }
            ListKey::AlreadyOpen => {
                self.sessions = None;
                self.notice = Some("That session is the one open.".into());
                Vec::new()
            }
            ListKey::Busy => {
                self.sessions = None;
                self.notice = Some(crate::session_lock::BUSY.into());
                Vec::new()
            }
            ListKey::Search(query) => vec![Effect::SearchSessions(query)],
            ListKey::Resume(id) => {
                self.sessions = None;
                vec![Effect::Resume(id)]
            }
            ListKey::Replay(id) => {
                self.sessions = None;
                vec![Effect::LoadReplay(id)]
            }
            ListKey::Export(id) => vec![Effect::Export(id)],
        }
    }

    fn replay_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(view) = self.replay.as_mut() else { return Vec::new() };
        match view.key(key) {
            ReplayKey::Nothing => Vec::new(),
            ReplayKey::Close => {
                self.replay = None;
                Vec::new()
            }
        }
    }

    /// A stored session arrived for the replay, or why it can't be read.
    pub(crate) fn replayed(&mut self, result: Result<nixxa_contracts::SessionRecord, String>) {
        match result {
            Ok(record) => self.replay = Some(ReplayView::new(record)),
            Err(why) => self.notice = Some(format!("Couldn't read that session: {why}")),
        }
    }

    /// An audit export was written, or why not.
    pub(crate) fn exported(&mut self, result: Result<String, String>) {
        self.notice = Some(match result {
            Ok(done) => done,
            Err(why) => format!("The export failed: {why}"),
        });
    }

    /// Opens the knowledge panel (`ctrl-k`, D-148) from the statuses the controller last
    /// reported, where each source lives, and whether it is on.
    fn open_knowledge(&mut self) {
        let rows: Vec<KnowledgeRow> = self
            .sources
            .iter()
            .map(|info| {
                let enabled = self.knowledge_sources.as_ref().is_none_or(|sources| sources.is_enabled(&info.id));
                let detail = self.knowledge_details.get(&info.id).cloned().unwrap_or_default();
                let never_send = self.policy.policy.never_sending(&info.id).is_some();
                KnowledgeRow { info: info.clone(), enabled, detail, never_send }
            })
            .collect();
        self.knowledge = Some(KnowledgeView::new(rows));
    }

    /// Opens the MCP servers panel (`/mcp`, D-196) from the servers this session was configured
    /// with, their statuses, where each runs, and whether it is on.
    fn open_mcp(&mut self) {
        let rows: Vec<McpRow> = self
            .mcp
            .iter()
            .map(|name| {
                let id = SourceId::new(name);
                let status = self.sources.iter().find(|info| info.id == id).map(|info| info.status.clone());
                let enabled = self.knowledge_sources.as_ref().is_none_or(|sources| sources.is_enabled(&id));
                let detail = self.knowledge_details.get(&id).cloned().unwrap_or_default();
                McpRow { name: name.clone(), status, detail, enabled }
            })
            .collect();
        self.mcp_view = Some(McpView::new(rows, self.knowledge_sources.is_some()));
    }

    fn worktrees_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(view) = self.worktrees.as_mut() else { return Vec::new() };
        match view.key(key) {
            WorktreeKey::Nothing => Vec::new(),
            WorktreeKey::Close => {
                self.worktrees = None;
                Vec::new()
            }
            WorktreeKey::ReadDiff(worktree) => vec![Effect::WorktreeDiff(worktree)],
            WorktreeKey::Merge(worktree) => vec![Effect::MergeWorktree(worktree)],
            WorktreeKey::Remove(worktree) => vec![Effect::RemoveWorktree(worktree)],
        }
    }

    /// The worktrees arrived for the review, or why not.
    pub(crate) fn worktrees_listed(&mut self, result: Result<Vec<WorktreeRow>, String>) {
        if let Some(view) = self.worktrees.as_mut() {
            view.loaded(result);
        }
    }

    /// A worktree's diff arrived, or why not.
    pub(crate) fn worktree_diff(&mut self, path: &Path, result: Result<String, String>) {
        if let Some(view) = self.worktrees.as_mut() {
            view.diff_loaded(path, result);
        }
    }

    /// A worktree was merged or removed, or why not: the list is read again after one that was.
    pub(crate) fn worktree_changed(&mut self, result: Result<String, String>) -> Vec<Effect> {
        let Some(view) = self.worktrees.as_mut() else { return Vec::new() };
        let worked = result.is_ok();
        view.changed(result);
        if worked { vec![Effect::ListWorktrees] } else { Vec::new() }
    }

    fn knowledge_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(view) = self.knowledge.as_mut() else { return Vec::new() };
        match view.key(key) {
            KnowledgeKey::Close => self.knowledge = None,
            KnowledgeKey::Toggle(id, enabled) => {
                if let Some(sources) = &self.knowledge_sources {
                    sources.set_enabled(&id, enabled);
                }
                // The skills listing is part of the instructions, fixed for the session: a
                // toggle can't take it back (D-148).
                let listing = if id.as_str() == "skills" && !enabled {
                    " Its listing stays in the instructions until the next session, but nothing can be loaded."
                } else {
                    ""
                };
                self.note(format!(
                    "Knowledge source {id} is {} for this session (its tools leave the agent's next step).{listing}",
                    if enabled { "on" } else { "off" }
                ));
            }
            KnowledgeKey::Nothing => {}
        }
        Vec::new()
    }

    fn mcp_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(view) = self.mcp_view.as_mut() else { return Vec::new() };
        match view.key(key) {
            McpKey::Close => self.mcp_view = None,
            McpKey::Toggle(id, enabled) => {
                if let Some(sources) = &self.knowledge_sources {
                    sources.set_enabled(&id, enabled);
                    self.note(format!(
                        "MCP server {id} is {} for this session (its tools leave the agent's next step).",
                        if enabled { "on" } else { "off" }
                    ));
                }
            }
            McpKey::Nothing => {}
        }
        Vec::new()
    }

    fn policy_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        // `c`: confirm the project's checks (D-085).
        if key.code == KeyCode::Char('c') && self.checks.as_ref().is_some_and(|(_, confirmed)| !confirmed) {
            return vec![Effect::ConfirmChecks];
        }
        let before: Vec<String> = self.policy.policy.protect.iter().map(|r| r.pattern.clone()).collect();
        match self.policy.key(key) {
            PolicyKey::Accept => match self.policy.accept() {
                Some(pending) => {
                    self.network.requested = requested_hosts(&pending.policy);
                    let after: Vec<String> = pending.policy.protect.iter().map(|r| r.pattern.clone()).collect();
                    vec![Effect::AcceptPolicy { pending: Box::new(pending), remount: before != after }]
                }
                None => Vec::new(),
            },
            PolicyKey::Nothing | PolicyKey::Close => Vec::new(),
        }
    }

    /// The policy in force when the workplace was set up (#5): what the sandbox keeps, the
    /// files that couldn't be read (said loudly), and the network the project asks for.
    pub(crate) fn policy_in_force(
        &mut self,
        sources: crate::policy::Sources,
        protection: Option<Result<nixxa_contracts::Protection, String>>,
    ) {
        let policy = sources.policy();
        for problem in &policy.problems {
            self.note(format!(
                "✗ Policy problem, {}: {}. Until it's fixed, every action asks, even in Auto (ctrl+p shows the policy).",
                problem.source, problem.message
            ));
        }
        let files = sources.project.len() + usize::from(sources.user.is_some());
        if files > 0 && policy.problems.is_empty() {
            let protect = policy.protect.len();
            let kept = match &protection {
                Some(Ok(p)) if p.how == nixxa_contracts::ProtectionKind::ReadOnlyMounts => "read-only in the sandbox",
                _ if protect > 0 => "refused at the gate only: commands here can still change them",
                _ => "",
            };
            let paths = if protect > 0 { format!(", {protect} protected path rule(s), {kept}") } else { String::new() };
            self.note(format!("Project policy read from {files} file(s){paths}. ctrl+p shows it."));
        }
        if !policy.network.is_empty() {
            self.note(format!(
                "The project asks for network access to {}. Nothing is allowed unless you choose to (ctrl+n, then r).",
                policy.network.iter().map(|r| r.pattern.clone()).collect::<Vec<_>>().join(", ")
            ));
        }
        self.network.requested = requested_hosts(&policy);
        self.policy.sources = sources;
        self.policy.policy = policy;
        self.policy.protection = protection;
    }

    /// The policy files as read just now: a change waits for the user.
    pub(crate) fn policy_read(&mut self, sources: crate::policy::Sources) {
        if let Some(pending) = self.policy.offer(sources) {
            let changes = pending.changes.join("; ");
            self.note(format!(
                "A policy file changed ({changes}). It isn't in force: ctrl+p to look, then y to accept or n to keep the \
                 policy as it is."
            ));
        }
    }

    /// The sandbox applied the accepted policy's protected paths, or couldn't.
    pub(crate) fn protected(&mut self, result: Result<nixxa_contracts::Protection, String>, restarted: bool) {
        match &result {
            Ok(_) if restarted => self.note(
                "The new policy is in force. The sandbox restarted to apply the protected paths: its jobs and the \
                 terminal ended.",
            ),
            Ok(_) => self.note("The new policy is in force."),
            Err(why) => {
                self.note(format!("The new policy is in force at the gate; the sandbox couldn't apply it: {why}."))
            }
        }
        self.policy.protection = Some(result);
    }

    fn network_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let access = self.sandbox.as_ref().map(|caps| caps.network.clone());
        match self.network.key(key, access.as_ref()) {
            PanelKey::Apply(policy) => vec![Effect::SetNetwork(policy)],
            PanelKey::Nothing | PanelKey::Close => Vec::new(),
        }
    }

    /// The sandbox applied a network policy, or couldn't. A change is recorded in the session.
    pub(crate) fn network_set(&mut self, result: Result<NetworkPolicy, String>) -> Vec<Effect> {
        match result {
            Ok(policy) => {
                if let Some(caps) = self.sandbox.as_mut() {
                    caps.network = NetworkAccess::Controlled(policy.clone());
                }
                vec![Effect::Send(Command::Note(network::note(&policy)))]
            }
            Err(why) => {
                // The panel shows what was asked for; put it back to what the sandbox applies.
                if let Some(NetworkAccess::Controlled(policy)) = self.sandbox.as_ref().map(|caps| &caps.network) {
                    self.network.mode = match policy {
                        NetworkPolicy::Off => Mode::Off,
                        NetworkPolicy::Allow(_) => Mode::Allow,
                        NetworkPolicy::Open => Mode::Open,
                    };
                }
                self.network.error = Some(format!("the network wasn't changed: {why}"));
                Vec::new()
            }
        }
    }

    /// Something happened in the sandbox.
    pub(crate) fn sandbox_event(&mut self, event: SandboxEvent) {
        match event {
            SandboxEvent::NetRequest(request) => self.network.record(request),
            // Job results are shown from Stage 6 PR D.
            SandboxEvent::JobFinished { .. } => {}
        }
    }

    fn ctrl_c(&mut self) -> Vec<Effect> {
        let now = Instant::now();
        if self.last_ctrl_c.is_some_and(|last| now.duration_since(last) < QUIT_WINDOW) {
            return vec![Effect::Quit];
        }
        self.last_ctrl_c = Some(now);
        if self.busy {
            self.notice = Some("interrupting… (ctrl-c again to quit)".into());
            vec![Effect::Send(Command::Interrupt)]
        } else {
            self.notice = Some("press ctrl-c again to quit".into());
            Vec::new()
        }
    }

    /// Answers the approval prompt on screen: the arrows move the choice, Enter takes it, and
    /// `y`/`n` are shortcuts for the two. Any other key is held back until it is answered.
    fn answer_approval(&mut self, code: KeyCode) {
        const OPTIONS: usize = 2;
        let verdict = match code {
            KeyCode::Up | KeyCode::Left => {
                self.approval_choice = (self.approval_choice + OPTIONS - 1) % OPTIONS;
                return;
            }
            KeyCode::Down | KeyCode::Right | KeyCode::Tab => {
                self.approval_choice = (self.approval_choice + 1) % OPTIONS;
                return;
            }
            KeyCode::Char('y' | 'Y') => Verdict::Allow,
            KeyCode::Char('n' | 'N') => Verdict::Deny("denied by the user".into()),
            KeyCode::Enter if self.approval_choice == 0 => Verdict::Allow,
            KeyCode::Enter => Verdict::Deny("denied by the user".into()),
            _ => return,
        };
        if let Some(prompt) = self.approvals.pop_front() {
            prompt.answer(verdict);
        }
        self.approval_choice = 0;
    }

    /// While a project skill waits for its first yes: y approves it, n or esc leaves it.
    fn answer_pending_skill(&mut self, key: KeyEvent) -> Option<Vec<Effect>> {
        let name = self.pending_skill.clone()?;
        match key.code {
            KeyCode::Char('y') => {
                self.pending_skill = None;
                let approved = self.skills.as_ref().is_some_and(|skills| skills.approve(&name));
                if approved {
                    self.note(format!("The project skill `{name}` is approved for this session."));
                } else {
                    self.note(format!("No project skill is named `{name}`."));
                }
                Some(Vec::new())
            }
            KeyCode::Char('n') | KeyCode::Esc => {
                self.pending_skill = None;
                self.note(format!("The project skill `{name}` was not approved."));
                Some(Vec::new())
            }
            _ => Some(Vec::new()),
        }
    }

    /// While a project command waits for its first yes: y runs it, n or esc skips it, and every
    /// other key is held back.
    fn answer_pending_command(&mut self, key: KeyEvent) -> Option<Vec<Effect>> {
        let (command, arguments) = self.pending_command.clone()?;
        match key.code {
            KeyCode::Char('y') => {
                self.pending_command = None;
                self.approved_commands.insert(command.path.clone());
                Some(self.run_command(&command, &arguments))
            }
            KeyCode::Char('n') | KeyCode::Esc => {
                self.pending_command = None;
                self.note(format!("Command /{} skipped.", command.name));
                Some(Vec::new())
            }
            _ => Some(Vec::new()),
        }
    }

    /// What a slash command does, or `None` when the text isn't one and is sent as a message.
    /// A built-in wins over a file of the same name.
    fn slash(&mut self, text: &str) -> Option<Vec<Effect>> {
        let text = text.trim();
        let (name, arguments) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let name = name.strip_prefix('/')?.to_lowercase();
        if name != "auto" {
            self.auto_again = false;
        }
        let arguments = arguments.trim();
        match name.as_str() {
            "undo" => return Some(self.open_undo()),
            "index" => return Some(self.index_workspace()),
            "plan" => {
                self.enter_mode(ApprovalMode::Plan);
                return Some(vec![Effect::Send(Command::Mode(ApprovalMode::Plan))]);
            }
            "ask" => {
                self.enter_mode(ApprovalMode::Ask);
                return Some(vec![Effect::Send(Command::Mode(ApprovalMode::Ask))]);
            }
            "auto" => {
                if self.here && !self.auto_again {
                    self.auto_again = true;
                    self.notice =
                        Some("Auto in your real files, without isolation? Type /auto again to confirm.".into());
                    return Some(Vec::new());
                }
                self.auto_again = false;
                self.enter_mode(ApprovalMode::Auto);
                return Some(vec![Effect::Send(Command::Mode(ApprovalMode::Auto))]);
            }
            "net" => {
                self.network.open = true;
                self.network.error = None;
                return Some(Vec::new());
            }
            "mcp" => {
                self.open_mcp();
                return Some(Vec::new());
            }
            "terminal" => return Some(self.toggle_terminal()),
            "connect" => return Some(self.open_accounts()),
            "model" => return Some(self.open_model_picker()),
            "replay" => {
                self.sessions = Some(SessionList::new(&self.root, self.session.clone()));
                return Some(vec![Effect::ListSessions]);
            }
            "export" => {
                let Some(id) = self.session.clone() else {
                    self.notice = Some("No session to export yet.".into());
                    return Some(Vec::new());
                };
                return Some(vec![Effect::Export(id)]);
            }
            "skills" => {
                self.skills_command(arguments);
                return Some(Vec::new());
            }
            "help" => {
                self.help();
                return Some(Vec::new());
            }
            _ => {}
        }
        // A command file. It is cloned so the borrow ends before anything changes.
        let command = self.commands.find(&name)?.clone();
        if command.origin == crate::commands::Origin::Project && !self.approved_commands.contains(&command.path) {
            self.note(format!("The project adds the command /{}:\n\n{}", command.name, command.text));
            self.note("Press y to run it this first time, n to skip.");
            self.pending_command = Some((command, arguments.to_string()));
            return Some(Vec::new());
        }
        Some(self.run_command(&command, arguments))
    }

    /// Sends a command's expanded template as the user's message.
    fn run_command(&mut self, command: &crate::commands::Template, arguments: &str) -> Vec<Effect> {
        let text = command.expand(arguments);
        if text.trim().is_empty() {
            self.note(format!("/{} is empty, so nothing was sent.", command.name));
            return Vec::new();
        }
        if self.busy {
            let shown = self.scrubber.as_ref().map_or_else(|| text.clone(), |scrubber| scrubber.scrub(&text).text);
            self.queued.push_back(shown);
        }
        vec![Effect::Send(Command::UserMessage(UserMessage { text, send_anyway: Vec::new(), from_terminal: false }))]
    }

    /// Lists the built-in commands and the ones found in the user's and project's folders.
    fn help(&mut self) {
        let mut lines = vec!["Commands:".to_string()];
        for builtin in crate::commands::BUILTINS {
            lines.push(format!("  /{:<10} {}", builtin.name, builtin.description));
        }
        if !self.commands.is_empty() {
            lines.push(String::new());
            lines.push("From your folders:".into());
            for command in self.commands.all() {
                let origin = match command.origin {
                    crate::commands::Origin::User => "your",
                    crate::commands::Origin::Project => "this project's",
                };
                lines.push(format!("  /{}   ({origin} command)", command.name));
            }
        }
        lines.push(String::new());
        lines.push("A command is a Markdown template: $ARGUMENTS in it becomes what you type after the name.".into());
        self.note(lines.join("\n"));
    }

    /// `/skills`: what was found, and `/skills approve <name>` for a project's.
    fn skills_command(&mut self, arguments: &str) {
        let Some(skills) = self.skills.clone() else {
            self.note("No skills folder was read this session.");
            return;
        };
        let (verb, name) = arguments.split_once(char::is_whitespace).unwrap_or((arguments, ""));
        let name = name.trim();
        match verb {
            "" => {
                let list = skills.list();
                if list.is_empty() {
                    self.note("No skills found in your folders or this project's.");
                    return;
                }
                let mut lines = vec!["Skills:".to_string()];
                for skill in list {
                    let origin = match (skill.project, skill.approved) {
                        (false, _) => "yours",
                        (true, true) => "this project's, approved",
                        (true, false) => "this project's, not approved",
                    };
                    lines.push(format!("  {} - {} ({origin})", skill.name, skill.description));
                }
                lines.push("Approve a project's skill with /skills approve <name>.".into());
                self.note(lines.join("\n"));
            }
            "approve" => match skills.preview(name) {
                None => self.note(format!("No project skill is named `{name}`.")),
                Some(preview) => {
                    self.note(format!(
                        "The project skill `{name}` is {} ({} bytes):\n\n{}\n\nPress y to approve it for this session, n to skip.",
                        preview.path.display(),
                        preview.bytes,
                        preview.text
                    ));
                    self.pending_skill = Some(name.to_string());
                }
            },
            other => self.note(format!(
                "There is no `/skills {other}`: /skills lists them, and /skills approve <name> approves a project's."
            )),
        }
    }

    fn edit_input(&mut self, key: KeyEvent) -> Vec<Effect> {
        if let Some(answer) = self.answer_pending_skill(key) {
            return answer;
        }
        if let Some(answer) = self.answer_pending_command(key) {
            return answer;
        }
        if let Some(answer) = self.hint_key(key) {
            return answer;
        }
        let before = self.input.clone();
        let effects = self.edit_text(key);
        if self.input != before {
            self.selected_hint = 0;
            self.hints_hidden = false;
        }
        effects
    }

    /// The popup's keys while it is open: ↑/↓ choose, `tab` completes, `enter` runs a command
    /// (or completes a file), `esc` hides it. `None` for any other key, which is typed.
    fn hint_key(&mut self, key: KeyEvent) -> Option<Vec<Effect>> {
        let completion = self.popup()?;
        match key.code {
            KeyCode::Up => {
                self.selected_hint = self.selected_hint.saturating_sub(1);
                Some(Vec::new())
            }
            KeyCode::Down => {
                if self.selected_hint + 1 < completion.hints.len() {
                    self.selected_hint += 1;
                }
                Some(Vec::new())
            }
            KeyCode::Esc => {
                self.hints_hidden = true;
                Some(Vec::new())
            }
            KeyCode::Enter if completion.kind == Completing::Slash => {
                let hint = chosen(&completion.hints, self.selected_hint)?.text.clone();
                self.input.clear();
                Some(self.slash(&hint).unwrap_or_default())
            }
            KeyCode::Enter if completion.kind == Completing::Mention => {
                self.complete_hint(&completion);
                Some(Vec::new())
            }
            _ => None,
        }
    }

    /// Puts the chosen hint in place of the token being completed.
    fn complete_hint(&mut self, completion: &Completion) {
        let Some(hint) = chosen(&completion.hints, self.selected_hint) else { return };
        self.input.replace_range(completion.start.., &format!("{} ", hint.text));
        self.selected_hint = 0;
    }

    /// The token at the end of the input being completed, with its matches: a slash command or
    /// an `@` file mention.
    pub(crate) fn completion(&mut self) -> Option<Completion> {
        let start = match self.input.rfind(char::is_whitespace) {
            Some(at) => at + self.input[at..].chars().next().map_or(1, char::len_utf8),
            None => 0,
        };
        let token = self.input[start..].to_string();
        let (kind, typed) = match token.chars().next()? {
            '/' => (Completing::Slash, token[1..].to_string()),
            '@' => (Completing::Mention, token[1..].to_string()),
            _ => return None,
        };
        let hints = match kind {
            Completing::Slash => self.command_hints(&typed),
            Completing::Mention => self.file_hints(&typed),
        };
        Some(Completion { start, typed: token, kind, hints })
    }

    /// The rest of the chosen hint, shown after the cursor as grey text.
    pub(crate) fn ghost(&mut self) -> Option<String> {
        let completion = self.popup()?;
        let hint = chosen(&completion.hints, self.selected_hint)?;
        hint.text.strip_prefix(&completion.typed).map(str::to_string).filter(|rest| !rest.is_empty())
    }

    /// The suggestion popup to show, if any: the token being completed while the input is
    /// focused and the user hasn't hidden it.
    pub(crate) fn popup(&mut self) -> Option<Completion> {
        if self.focus != Focus::Input || self.hints_hidden {
            return None;
        }
        let completion = self.completion()?;
        (!completion.hints.is_empty()).then_some(completion)
    }

    /// The chosen line of the popup.
    pub(crate) fn selected_hint(&self) -> usize {
        self.selected_hint
    }

    /// The slash commands matching `typed`: the built-ins, then the user's and project's files
    /// (a name a built-in has is not repeated). A name that starts with it comes before one that
    /// only contains it.
    fn command_hints(&self, typed: &str) -> Vec<Hint> {
        let wanted = typed.to_lowercase();
        let matched = |name: &str| name.to_lowercase().contains(&wanted);
        let mut hints: Vec<Hint> = crate::commands::BUILTINS
            .iter()
            .filter(|builtin| matched(builtin.name))
            .map(|builtin| Hint { text: format!("/{}", builtin.name), description: builtin.description.to_string() })
            .collect();
        let builtin = |name: &str| crate::commands::BUILTINS.iter().any(|builtin| builtin.name == name);
        hints.extend(
            self.commands
                .all()
                .iter()
                .filter(|command| matched(&command.name) && !builtin(&command.name))
                .map(|command| Hint { text: format!("/{}", command.name), description: command.summary() }),
        );
        hints.sort_by_key(|hint| !hint.text[1..].to_lowercase().starts_with(&wanted));
        hints
    }

    /// The files under the mention root matching `typed`, a path that starts with it first.
    fn file_hints(&mut self, typed: &str) -> Vec<Hint> {
        let Some(root) = self.mention_root.clone() else { return Vec::new() };
        let files = self.files.get_or_insert_with(|| files_under(&root));
        let wanted = typed.to_lowercase();
        let mut matching: Vec<&String> = files.iter().filter(|file| file.to_lowercase().contains(&wanted)).collect();
        matching.sort_by_key(|file| (!file.to_lowercase().starts_with(&wanted), (*file).clone()));
        matching
            .into_iter()
            .take(HINTS_MAX)
            .map(|file| Hint { text: format!("@{file}"), description: String::new() })
            .collect()
    }

    /// Looks for `@` mentions under `root` from now on (`None` for an empty sandbox), forgetting
    /// the files looked at before.
    pub(crate) fn mentions_from(&mut self, root: Option<PathBuf>) {
        self.mention_root = root;
        self.files = None;
    }

    fn edit_text(&mut self, key: KeyEvent) -> Vec<Effect> {
        // The transcript scrolls while the message is being typed, not only when it has focus.
        if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            self.scroll_transcript(key.code);
            return Vec::new();
        }
        let newline = key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT);
        match key.code {
            KeyCode::Enter if newline => self.input.push('\n'),
            KeyCode::Enter => {
                let secrets = self.input_secrets();
                let text = std::mem::take(&mut self.input);
                let send_anyway: Vec<String> = std::mem::take(&mut self.send_anyway)
                    .into_iter()
                    .filter(|placeholder| secrets.iter().any(|found| &found.placeholder == placeholder))
                    .collect();
                let from_terminal = std::mem::take(&mut self.shared);
                if let Some(effects) = self.slash(&text) {
                    return effects;
                }
                if !text.trim().is_empty() {
                    if self.busy {
                        // The controller runs it after the current turn; show it until then, as
                        // the controller will record it.
                        let shown = self.scrubber.as_ref().map_or_else(|| text.clone(), |s| s.scrub(&text).text);
                        self.queued.push_back(shown);
                    }
                    return vec![Effect::Send(Command::UserMessage(UserMessage { text, send_anyway, from_terminal }))];
                }
            }
            // alt+1…9: send that secret as it is, or not, after all (D-077).
            KeyCode::Char(digit @ '1'..='9')
                if key.modifiers.contains(KeyModifiers::ALT) && !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                let secrets = self.input_secrets();
                let n = digit as usize - '1' as usize;
                match secrets.get(n) {
                    Some(found) => {
                        if let Some(at) = self.send_anyway.iter().position(|p| *p == found.placeholder) {
                            self.send_anyway.remove(at);
                        } else {
                            self.send_anyway.push(found.placeholder.clone());
                        }
                    }
                    None => self.input.push(digit),
                }
            }
            KeyCode::Char(c) if types_text(&key) => self.input.push(c),
            KeyCode::Backspace => {
                self.input.pop();
            }
            _ => {}
        }
        Vec::new()
    }

    /// The transcript's keys: ↑/↓ (k/j) choose an action, pgup/pgdn scroll, home/end the top
    /// and the newest (D-164).
    fn transcript_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Char('k') | KeyCode::Up | KeyCode::Char('j') | KeyCode::Down => self.move_selection(code),
            _ => self.scroll_transcript(code),
        }
    }

    /// The mouse wheel (D-195): over the terminal it scrolls its scrollback, else the transcript,
    /// three lines a notch as most terminals scroll. It works in every focus, like pgup/pgdn,
    /// so a touchpad scrolls the chat from the message box too.
    pub(crate) fn wheel(&mut self, up: bool) {
        const LINES: usize = 3;
        if self.terminal.shown {
            self.terminal.wheel(up);
            return;
        }
        self.scroll_back =
            if up { self.scroll_back.saturating_add(LINES) } else { self.scroll_back.saturating_sub(LINES) };
    }

    /// pgup/pgdn scroll the transcript, home goes to its top and end back to the newest and the
    /// bottom. Works from the message box too, so history can be read while typing.
    fn scroll_transcript(&mut self, code: KeyCode) {
        const PAGE: usize = 10;
        match code {
            KeyCode::PageUp => self.scroll_back = self.scroll_back.saturating_add(PAGE),
            KeyCode::PageDown => self.scroll_back = self.scroll_back.saturating_sub(PAGE),
            KeyCode::Home => self.scroll_back = usize::MAX,
            KeyCode::End => {
                self.selected = None;
                self.scroll_back = 0;
            }
            _ => {}
        }
    }

    /// Chooses the action before or after the chosen one; the first press chooses the newest.
    fn move_selection(&mut self, code: KeyCode) {
        let Some(last) = self.activity.len().checked_sub(1) else { return };
        let next = match (self.selected, code) {
            (None, _) => last,
            (Some(current), KeyCode::Char('k') | KeyCode::Up) => current.saturating_sub(1),
            (Some(current), _) => (current + 1).min(last),
        };
        self.selected = Some(next);
        self.reveal = true;
    }
}

/// The most hints a popup holds.
const HINTS_MAX: usize = 20;

/// The chosen hint, if there is one.
fn chosen(hints: &[Hint], selected: usize) -> Option<&Hint> {
    hints.get(selected.min(hints.len().saturating_sub(1)))
}

/// Every file under `root`, relative and with `/`, leaving out hidden folders and build output.
fn files_under(root: &Path) -> Vec<String> {
    const FILES_MAX: usize = 5000;
    const SKIP: [&str; 10] =
        [".git", "target", "node_modules", ".venv", "venv", "__pycache__", "dist", "build", ".next", ".nixxa"];
    let mut files = Vec::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || SKIP.contains(&name.as_str()) {
                continue;
            }
            let Ok(kind) = entry.file_type() else { continue };
            let path = entry.path();
            if kind.is_dir() {
                folders.push(path);
            } else if kind.is_file() {
                if let Ok(relative) = path.strip_prefix(root) {
                    files.push(
                        relative
                            .components()
                            .map(|part| part.as_os_str().to_string_lossy())
                            .collect::<Vec<_>>()
                            .join("/"),
                    );
                }
            }
        }
        if files.len() >= FILES_MAX {
            break;
        }
    }
    files.sort();
    files.truncate(FILES_MAX);
    files
}

/// The dots of the thinking line, three frames moved by the spinner: `.`, `..`, `...` (D-197).
fn thinking_dots(spinner: usize) -> &'static str {
    match spinner % 3 {
        0 => ".",
        1 => "..",
        _ => "...",
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use nixxa_contracts::{Action, ActionId, Message, SandboxAction, SourceId, SourceStatus, Timestamp, TurnId, Usage};

    use super::*;
    use crate::setup::{KeyForm, Step};

    /// A newer release is said once in the conversation and kept for the status line (D-189).
    #[test]
    fn a_newer_release_is_noted_once() {
        let mut app = App::new(false);
        let release = crate::update::Release { version: crate::update::Version(9, 9, 9), url: "u".into() };
        app.update_available(release.clone());
        app.update_available(release);
        let notes: Vec<&str> =
            app.conversation.iter().map(|e| e.text.as_str()).filter(|t| t.contains("is available")).collect();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("9.9.9"));
        assert_eq!(app.update.as_ref().map(|r| r.version), Some(crate::update::Version(9, 9, 9)));
    }

    /// The landing holds while the session is new and gives way once anything happens in it.
    #[test]
    fn the_landing_shows_only_while_the_session_is_new() {
        let mut app = App::new(false);
        assert!(app.landing());
        // Typing doesn't end it: the landing gives way to the first message, not the first key.
        type_text(&mut app, "hello");
        assert!(app.landing());
        app.input.clear();
        assert!(app.landing());
        // A turn in flight leaves it, and so does its first message.
        app.apply(Event::TurnStarted { turn: turn() });
        assert!(!app.landing());
        app.apply(Event::Message { turn: turn(), message: Message::text(Role::User, "hello", Timestamp(0)) });
        assert!(!app.landing());
        // A note is shown on the landing, not instead of it; a real message takes over.
        app.start_over();
        assert!(app.landing());
        app.note("something happened");
        assert!(app.landing(), "a note is shown on the landing, not instead of it");
        app.apply(Event::Message { turn: turn(), message: Message::text(Role::User, "hello", Timestamp(0)) });
        assert!(!app.landing());
    }

    fn key_form(app: &App) -> &KeyForm {
        match &app.setup.as_ref().expect("setup is open").step {
            Step::Key(form) => form,
            _ => panic!("not on the key form"),
        }
    }

    pub(crate) fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl_c() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
    }

    fn turn() -> TurnId {
        TurnId::new("turn-0")
    }

    fn request(id: &str) -> ActionRequest {
        ActionRequest {
            id: ActionId::new(id),
            action: Action::Sandbox {
                action: SandboxAction::Exec { command: "ls".into(), cwd: None, timeout_ms: None, background: false },
            },
            reason: None,
        }
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
    }

    const KEY: &str = "sk-ant-api03-SECRETSECRET-wxyz";

    pub(crate) fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn input(effects: &[Effect]) -> Vec<u8> {
        effects
            .iter()
            .flat_map(|effect| match effect {
                Effect::TerminalInput(bytes) => bytes.clone(),
                other => panic!("only terminal input expected, got {other:?}"),
            })
            .collect()
    }

    /// An app with an open terminal the user is typing in.
    fn typing() -> App {
        let mut app = App::new(true);
        let opened = app.handle_key(ctrl('t'));
        assert!(matches!(opened.as_slice(), [Effect::OpenTerminal(_)]), "{opened:?}");
        let noted = app.terminal_opened(Ok(()));
        assert!(
            matches!(noted.as_slice(), [Effect::Send(Command::Note(note))] if note.contains("opened a terminal")),
            "{noted:?}"
        );
        app
    }

    fn job_finished(job: &str, exit_code: Option<i32>, command: &str) -> Event {
        Event::JobFinished {
            job: nixxa_contracts::JobId::new(job),
            command: command.into(),
            exit_code,
            duration_ms: 3100,
            status: format!("job {job} exited after 3.1 s"),
        }
    }

    fn delivered(app: &mut App) -> crate::notify::tests::FakeNotifier {
        let mut fake = crate::notify::tests::FakeNotifier::default();
        crate::notify::deliver(app.take_alerts(), &mut fake);
        fake
    }

    #[test]
    fn a_job_ending_while_the_user_is_here_only_counts_on_the_badge() {
        let mut app = App::new(true);
        app.apply(job_finished("j1", Some(0), "cargo build"));
        let fake = delivered(&mut app);
        assert_eq!((fake.bells, fake.desktop.len()), (0, 0), "present: no bell, no desktop");
        assert_eq!(app.notifications.unseen, 1);
        assert!(matches!(&app.happenings[..], [(_, Happening::JobEnded { exit_code: Some(0), .. })]));
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(app.notifications.unseen, 0, "seen once the user presses a key");
    }

    #[test]
    fn away_the_channels_fire_and_a_wake_up_turn_says_so() {
        let mut app = App::new(true);
        app.focus_changed(false);
        app.apply(job_finished("j1", Some(2), "cargo test \u{1b}]0;x\u{7}"));
        let fake = delivered(&mut app);
        assert_eq!(
            fake.desktop,
            vec![("Nixxa".to_string(), "job j1 failed (exit 2): cargo test ^[]0;x^G".to_string())]
        );
        assert_eq!(fake.bells, 1);
        app.apply(Event::WakeUp { turn: turn(), jobs: vec![nixxa_contracts::JobId::new("j1")] });
        app.apply(Event::TurnStarted { turn: turn() });
        app.apply(Event::TurnDone { turn: turn() });
        let fake = delivered(&mut app);
        assert_eq!(fake.desktop[0].1, "the agent finished the turn a job woke it for");
        app.apply(Event::TurnStarted { turn: turn() });
        app.apply(Event::TurnDone { turn: turn() });
        assert_eq!(delivered(&mut app).desktop[0].1, "the agent finished its turn", "only that turn was a wake-up");
        assert_eq!(app.notifications.unseen, 3);
        assert!(matches!(app.happenings[1].1, Happening::WakeUp { .. }));
    }

    #[test]
    fn typing_in_the_terminal_counts_as_away() {
        let mut app = typing();
        app.apply(job_finished("j1", Some(0), "cargo build"));
        assert_eq!(delivered(&mut app).desktop.len(), 1);
        app.handle_key(ctrl(']'));
        app.apply(job_finished("j2", Some(0), "cargo build"));
        assert_eq!(delivered(&mut app).desktop.len(), 0, "back in the app: present");
    }

    #[test]
    fn in_the_terminal_every_key_goes_to_the_shell_but_ctrl_bracket() {
        let mut app = App::new(true);
        assert_eq!(app.handle_key(ctrl('t')), vec![Effect::OpenTerminal(TerminalSize { cols: 80, rows: 24 })]);
        assert_eq!(app.focus, Focus::Terminal);
        assert!(app.handle_key(key(KeyCode::Char('a'))).is_empty(), "nothing goes anywhere before it is open");
        app.terminal_opened(Ok(()));
        let keys = [
            key(KeyCode::Char('l')),
            ctrl('c'),
            ctrl('c'),
            ctrl('t'),
            ctrl('n'),
            ctrl('s'),
            ctrl('a'),
            key(KeyCode::Tab),
            key(KeyCode::BackTab),
            key(KeyCode::Esc),
            key(KeyCode::Enter),
        ];
        let mut sent = Vec::new();
        for k in keys {
            sent.extend(input(&app.handle_key(k)));
        }
        assert_eq!(sent, b"l\x03\x03\x14\x0e\x13\x01\t\x1b[Z\x1b\r");
        assert!(!app.network.open && app.sessions.is_none() && app.setup.is_none(), "no shortcut fired");
        assert_eq!(app.mode, ApprovalMode::Ask, "shift-tab went to the shell");
        assert_eq!(app.focus, Focus::Terminal);
        assert!(app.input.is_empty() && app.conversation.is_empty(), "nothing typed reached the conversation");
        assert_eq!(input(&app.paste("ls\nls -a")), b"ls\rls -a");

        // ctrl+] leaves; the pane's own keys and the app's shortcuts work again.
        assert!(app.handle_key(ctrl(']')).is_empty());
        assert!(!app.terminal.typing);
        assert!(app.handle_key(key(KeyCode::Char('x'))).is_empty());
        assert!(app.paste("not for the shell").is_empty());
        assert!(app.handle_key(ctrl('t')).is_empty(), "hides it; it keeps running");
        assert!(!app.terminal.shown && app.focus == Focus::Input);
        assert!(app.handle_key(ctrl('t')).is_empty(), "shows it again: no second terminal");
        assert!(app.terminal.typing && app.focus == Focus::Terminal);
        // ctrl+] twice sends ctrl+] (vim's tag jump).
        app.handle_key(ctrl(']'));
        assert_eq!(input(&app.handle_key(ctrl(']'))), vec![0x1d]);
        assert!(app.terminal.typing);
    }

    #[test]
    fn typing_in_the_terminal_never_answers_an_approval() {
        let mut app = typing();
        let (prompt, mut answer) = PendingApproval::for_test(request("a1"), "exec asks first");
        app.ask(prompt);
        for c in ['y', 'Y', 'n'] {
            assert_eq!(input(&app.handle_key(key(KeyCode::Char(c)))), c.to_string().into_bytes());
        }
        assert!(answer.try_recv().is_err(), "the prompt is still waiting");
        app.handle_key(ctrl(']'));
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(answer.try_recv(), Ok(Verdict::Allow), "answered once the user left the terminal");
    }

    #[test]
    fn the_approval_is_chosen_with_the_arrows_or_its_shortcuts() {
        let mut app = App::new(true);
        let (prompt, mut answer) = PendingApproval::for_test(request("a1"), "exec asks first");
        app.ask(prompt);
        // The choice starts on deny, so a reflexive enter refuses; an arrow moves it to allow.
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(answer.try_recv(), Ok(Verdict::Deny("denied by the user".into())));
        // A key that answers nothing is held back; the shortcuts answer directly.
        let (prompt, mut answer) = PendingApproval::for_test(request("a2"), "exec asks first");
        app.ask(prompt);
        assert!(app.handle_key(key(KeyCode::Char('x'))).is_empty());
        assert!(answer.try_recv().is_err(), "not answered by a key that isn't one");
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(answer.try_recv(), Ok(Verdict::Allow));
        // Up moves from deny to allow.
        let (prompt, mut answer) = PendingApproval::for_test(request("a3"), "exec asks first");
        app.ask(prompt);
        app.handle_key(key(KeyCode::Up));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(answer.try_recv(), Ok(Verdict::Allow));
        assert!(app.input.is_empty(), "answering never types");
    }

    #[test]
    fn tab_never_leaves_the_full_screen_terminal() {
        let mut app = typing();
        app.handle_key(ctrl(']'));
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Terminal, "the terminal fills the screen: nothing else to go to");
        assert!(!app.terminal.typing, "its own keys, not the shell's");
        app.handle_key(key(KeyCode::Char('i')));
        assert!(app.typing_in_terminal());
    }

    #[test]
    fn the_terminal_ending_is_recorded_and_ctrl_t_then_opens_a_new_one() {
        let mut app = typing();
        let closed = app.terminal_closed("the shell exited".into());
        assert_eq!(closed, vec![Effect::Send(Command::Note("The user's terminal closed (the shell exited).".into()))]);
        assert!(!app.terminal.typing);
        assert!(app.handle_key(key(KeyCode::Char('l'))).is_empty(), "nothing to type into");
        assert!(app.handle_key(ctrl('t')).is_empty(), "hides the closed one");
        assert!(matches!(app.handle_key(ctrl('t')).as_slice(), [Effect::OpenTerminal(_)]), "then opens a new one");
    }

    #[test]
    fn a_terminal_that_cannot_open_says_why() {
        let mut app = App::new(true);
        app.handle_key(ctrl('t'));
        assert!(app.terminal_opened(Err("this sandbox has no terminal".into())).is_empty());
        assert!(app.notice.as_deref().is_some_and(|n| n.contains("this sandbox has no terminal")), "{:?}", app.notice);
        assert!(matches!(&app.terminal.state, crate::terminal::State::Ended(why) if why.contains("no terminal")));
        assert!(app.terminal_closed("late".into()).is_empty(), "nothing to record: it never opened");
    }

    #[test]
    fn sharing_puts_the_lines_in_the_message_and_sends_nothing() {
        let mut app = typing();
        app.terminal_output(b"$ cargo test\r\nerror: 1 failed\r\n$ ");
        app.input = "why does this fail?".into();
        app.handle_key(ctrl(']'));
        assert!(app.handle_key(key(KeyCode::Char('s'))).is_empty());
        assert!(app.handle_key(key(KeyCode::Enter)).is_empty(), "nothing is sent");
        assert_eq!(app.input, "why does this fail?\nFrom my terminal:\n```\n$ cargo test\nerror: 1 failed\n```\n");
        assert_eq!(app.focus, Focus::Input, "the user edits it, then sends it");
    }

    #[test]
    fn the_setup_form_masks_all_but_the_last_four() {
        let mut app = App::new(true);
        app.open_setup(true);
        app.handle_key(key(KeyCode::Char('1')));
        type_text(&mut app, "sk-ant");
        assert_eq!(key_form(&app).masked(), "••••••", "short input shows no characters");
        type_text(&mut app, &KEY["sk-ant".len()..]);
        let masked = key_form(&app).masked();
        assert!(masked.ends_with("wxyz") && !masked.contains("SECRET") && !masked.contains("sk-ant"), "{masked}");
    }

    #[test]
    fn enter_checks_the_key_and_typing_waits_while_it_runs() {
        let mut app = App::new(true);
        app.open_setup(true);
        app.handle_key(key(KeyCode::Char('1')));
        type_text(&mut app, KEY);
        let effects = app.handle_key(key(KeyCode::Enter));
        assert_eq!(effects, vec![Effect::SaveKey(Secret::new(KEY))]);
        assert_eq!(key_form(&app).state, crate::setup::SetupState::Checking);
        type_text(&mut app, "zz");
        assert!(app.handle_key(key(KeyCode::Enter)).is_empty(), "one check at a time");
        assert!(key_form(&app).masked().ends_with("wxyz"), "typing is ignored while checking");
    }

    #[test]
    fn a_failed_check_is_shown_and_can_be_retried() {
        let mut app = App::new(true);
        app.open_setup(true);
        app.handle_key(key(KeyCode::Char('1')));
        type_text(&mut app, KEY);
        app.handle_key(key(KeyCode::Enter));
        app.account_saved(&Err("Anthropic rejected this key: invalid x-api-key".into()));
        assert_eq!(
            key_form(&app).state,
            crate::setup::SetupState::Failed("Anthropic rejected this key: invalid x-api-key".into())
        );
        app.handle_key(ctrl('u'));
        assert_eq!(key_form(&app).masked(), "");
        assert!(matches!(app.handle_key(key(KeyCode::Enter)).as_slice(), []), "an empty key isn't sent");
        assert_eq!(key_form(&app).state, crate::setup::SetupState::Failed("Paste a key first.".into()));
    }

    #[test]
    fn a_saved_key_closes_the_form_with_a_note() {
        let mut app = App::new(true);
        app.open_setup(true);
        let info = AccountInfo {
            account: nixxa_contracts::AccountRef::new("anthropic", "default"),
            method: nixxa_contracts::AuthMethod::ApiKey,
            is_default: true,
            hint: Some("wxyz".into()),
        };
        app.account_saved(&Ok(info));
        assert!(app.setup.is_none());
        assert_eq!(
            app.conversation.last().unwrap().text,
            "Saved the API key (…wxyz) for anthropic:default in the OS keychain."
        );
    }

    #[test]
    fn the_place_question_comes_first_and_enter_picks_the_highlighted_choice() {
        let mut app = App::new(true);
        app.ask_place(Vec::new());
        app.open_setup(true);
        app.paste("pasted");
        assert_eq!(app.handle_key(key(KeyCode::Char('1'))), vec![Effect::ChoosePlace(Place::Sandbox)]);
        assert!(app.place.is_none(), "answered");
        assert!(matches!(app.setup.as_ref().unwrap().step, Step::Choose { .. }), "setup got neither key nor paste");

        app.ask_place(Vec::new());
        assert!(app.handle_key(key(KeyCode::Esc)).is_empty(), "there is no way past it but answering");
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.handle_key(key(KeyCode::Enter)), vec![Effect::ChoosePlace(Place::Here)]);
        app.ask_place(Vec::new());
        assert_eq!(app.handle_key(key(KeyCode::Char('2'))), vec![Effect::ChoosePlace(Place::Here)]);
        app.ask_place(Vec::new());
        assert!(app.handle_key(key(KeyCode::Char('3'))).is_empty(), "opens the second question");
        assert_eq!(app.handle_key(key(KeyCode::Char('2'))), vec![Effect::ChoosePlace(Place::SandboxCopy)]);
        app.ask_place(vec![(Place::Here, "refused: your home directory".into())]);
        assert!(app.handle_key(key(KeyCode::Char('2'))).is_empty(), "a blocked place can't be picked");
        assert!(app.place.is_some());
        assert_eq!(app.handle_key(key(KeyCode::Char('4'))), vec![Effect::ChoosePlace(Place::Worktree)]);
        app.ask_place(Vec::new());
        assert!(app.handle_key(key(KeyCode::Char('5'))).is_empty(), "there is no fifth place");
        assert_eq!(app.handle_key(ctrl_c()), Vec::new(), "ctrl-c still works: the first warns");
        assert_eq!(app.handle_key(ctrl_c()), vec![Effect::Quit]);
    }

    #[test]
    fn esc_leaves_setup_only_when_an_account_already_exists() {
        let mut app = App::new(true);
        app.open_setup(true);
        app.handle_key(key(KeyCode::Esc));
        assert!(app.setup.is_some(), "first run: there is nothing to go back to");
        app.open_setup(false);
        app.handle_key(key(KeyCode::Esc));
        assert!(app.setup.is_none());
    }

    #[test]
    fn slash_connect_opens_the_accounts_only_when_available_and_a_there_adds_one() {
        let mut app = App::new(true);
        assert!(app.handle_key(ctrl('a')).is_empty(), "ctrl-a no longer opens anything");
        type_text(&mut app, "/connect");
        assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
        assert!(app.accounts.is_none(), "not with --fake");
        app.setup_available = true;
        app.account = Some(AccountRef::new("anthropic", "default"));
        assert!(app.handle_key(ctrl('a')).is_empty() && app.accounts.is_none());
        type_text(&mut app, "/connect");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), vec![Effect::ListAccounts]);
        assert!(app.accounts.as_ref().is_some_and(|v| v.in_use == app.account && !v.only_model));
        app.handle_key(key(KeyCode::Char('a')));
        assert!(app.accounts.is_none() && app.setup.as_ref().is_some_and(|f| !f.first_run), "a opens the setup");
    }

    #[test]
    fn slash_model_opens_the_picker_for_the_account_in_use_and_closes_once_saved() {
        let mut app = App::new(true);
        app.setup_available = true;
        type_text(&mut app, "/model");
        assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
        assert!(app.notice.as_deref().is_some_and(|n| n.contains("/connect")), "no account yet");
        let account = AccountRef::new("opencode-go", "default");
        app.account = Some(account.clone());
        type_text(&mut app, "/model");
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            vec![Effect::ListAccounts, Effect::ListAccountModels(account.clone())]
        );
        let models = vec![
            ModelInfo { id: "kimi-k3".into(), supports_tools: Some(true), free: None },
            ModelInfo { id: "glm-5.4".into(), supports_tools: Some(true), free: None },
        ];
        app.account_models_listed(&account, Ok(models));
        app.handle_key(key(KeyCode::Down));
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            vec![Effect::SaveAccountModel { account: account.clone(), model: "glm-5.4".into() }]
        );
        assert_eq!(
            app.account_model_saved(Ok((account.clone(), "glm-5.4".into()))),
            vec![Effect::SwitchAccount(account.clone())]
        );
        assert!(app.accounts.is_none(), "the picker closes once saved");
        // Esc leaves it without going to the accounts list.
        type_text(&mut app, "/model");
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Esc));
        assert!(app.accounts.is_none());
        // A failed model list shows its reason (and esc still leaves).
        type_text(&mut app, "/model");
        app.handle_key(key(KeyCode::Enter));
        app.account_models_listed(&account, Err("the provider is down".into()));
        assert_eq!(
            app.accounts.as_ref().unwrap().message,
            Some(("the provider is down".into(), false)),
            "the reason is shown, not an empty picker"
        );
        app.handle_key(key(KeyCode::Esc));
        assert!(app.accounts.is_none());
    }

    #[test]
    fn a_switch_mid_turn_says_when_it_applies_and_is_pending_until_the_session_confirms() {
        let mut app = App::new(true);
        app.setup_available = true;
        app.account = Some(AccountRef::new("gemini", "home"));
        type_text(&mut app, "/connect");
        app.handle_key(key(KeyCode::Enter));
        app.busy = true;
        let work = AccountRef::new("gemini", "work");
        app.switched(Ok(work.clone()));
        let view = app.accounts.as_ref().unwrap();
        assert!(view.message.as_ref().is_some_and(|(m, _)| m.contains("when the running turn ends")));
        assert_eq!(view.pending, Some(work.clone()));
        app.apply(Event::AccountChanged {
            account: work.clone(),
            brain: BrainInfo { provider: work.provider.clone(), model: "m".into(), context_window: None },
        });
        let view = app.accounts.as_ref().unwrap();
        assert_eq!((view.in_use.clone(), view.pending.clone()), (Some(work), None));
    }

    fn profile_data(account: &AccountRef) -> crate::wiring::ProfileData {
        crate::wiring::ProfileData {
            account: account.clone(),
            model: "openai/gpt-oss-20b".into(),
            profile: nixxa_brain::Profile::default(),
            preset: nixxa_brain::preset("openai/gpt-oss-20b"),
            context: Ok(nixxa_brain::ServerContext::Loaded(8_192)),
        }
    }

    #[test]
    fn e_opens_a_local_models_profile_and_saving_the_one_in_use_remakes_its_brain() {
        let local = AccountRef::new("local", "default");
        let mut app = App::new(true);
        app.setup_available = true;
        app.account = Some(local.clone());
        type_text(&mut app, "/connect");
        app.handle_key(key(KeyCode::Enter));
        let row = |account: &AccountRef| crate::wiring::AccountRow {
            info: AccountInfo { account: account.clone(), method: AuthMethod::Local, is_default: false, hint: None },
            model: Some("openai/gpt-oss-20b".into()),
            usage: None,
            default: false,
            pinned_here: false,
            env: false,
        };
        let hosted = AccountRef::new("openai", "default");
        app.accounts_listed(Ok(crate::wiring::Overview {
            rows: vec![row(&local), row(&hosted)],
            gone: vec![],
            problems: vec![],
        }));
        assert_eq!(app.handle_key(key(KeyCode::Char('e'))), vec![Effect::LoadProfile(local.clone())]);
        app.profile_loaded(Ok(profile_data(&local)));
        assert!(app.profile.is_some());
        app.handle_key(key(KeyCode::Char('p')));
        let effects = app.handle_key(key(KeyCode::Char('s')));
        let [Effect::SaveProfile { account, profile }] = effects.as_slice() else { panic!("{effects:?}") };
        assert_eq!((account, profile.reasoning_effort.as_deref()), (&local, Some("medium")));
        let effects = app.profile_saved(Ok(local.clone()));
        assert!(app.profile.is_none());
        assert_eq!(
            effects,
            vec![Effect::ListAccounts, Effect::SwitchAccount(local.clone())],
            "the session's brain is remade"
        );
        // Not for a hosted account.
        app.handle_key(key(KeyCode::Down));
        assert!(app.handle_key(key(KeyCode::Char('e'))).is_empty());
        assert!(app.accounts.as_ref().unwrap().message.as_ref().is_some_and(|(m, _)| m.contains("Only local models")));
    }

    #[test]
    fn a_local_step_cut_short_still_costs_nothing() {
        let mut app = App::new(true);
        app.apply(Event::UsageUnknown { account: AccountRef::new("local", "default") });
        assert!(!app.cost_unknown);
        app.apply(Event::UsageUnknown { account: AccountRef::new("openai", "default") });
        assert!(app.cost_unknown);
    }

    #[test]
    fn a_change_on_the_accounts_screen_is_said_and_the_list_read_again() {
        let mut app = App::new(true);
        app.setup_available = true;
        type_text(&mut app, "/connect");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.accounts_changed(Err("no".into())), vec![Effect::ListAccounts]);
        assert_eq!(app.accounts.as_ref().unwrap().message, Some(("no".into(), false)));
        app.handle_key(key(KeyCode::Esc));
        assert!(app.accounts.is_none());
        assert!(app.accounts_changed(Ok("late".into())).is_empty(), "closed: nothing to read again");
    }

    #[test]
    fn an_unknown_cost_makes_the_total_a_floor_and_a_switch_shows_the_new_account() {
        let mut app = App::new(true);
        let account = AccountRef::new("gemini", "work");
        let priced = nixxa_contracts::Usage {
            input_tokens: 1,
            output_tokens: 1,
            cached_tokens: 0,
            cost_micro_usd: Some(10_000),
        };
        app.apply(Event::Usage { account: account.clone(), usage: priced });
        assert!(!app.cost_unknown);
        app.apply(Event::UsageUnknown { account: account.clone() });
        assert!(app.cost_unknown && app.cost_micro_usd == 10_000);
        let mut app = App::new(true);
        let unpriced = nixxa_contracts::Usage { cost_micro_usd: None, ..priced };
        app.apply(Event::Usage { account: account.clone(), usage: unpriced });
        assert!(app.cost_unknown, "no price is not free");
        app.apply(Event::AccountChanged {
            account: account.clone(),
            brain: BrainInfo {
                provider: account.provider.clone(),
                model: "gemini-3.8-flash".into(),
                context_window: Some(1_048_576),
            },
        });
        assert_eq!(app.account, Some(account));
        assert_eq!(app.brain.as_ref().map(|b| b.model.as_str()), Some("gemini-3.8-flash"));
        assert_eq!(
            app.brain.as_ref().and_then(|b| b.context_window),
            Some(1_048_576),
            "the window comes with the model"
        );
    }

    #[test]
    fn a_paste_goes_to_the_setup_form_without_whitespace() {
        let mut app = App::new(true);
        app.open_setup(true);
        app.handle_key(key(KeyCode::Char('1')));
        app.paste(&format!("  {KEY}\n"));
        assert_eq!(app.handle_key(key(KeyCode::Enter)), vec![Effect::SaveKey(Secret::new(KEY))]);
        assert!(app.input.is_empty());
    }

    fn stored(id: &str, root: PathBuf) -> nixxa_contracts::SessionInfo {
        nixxa_contracts::SessionInfo {
            id: SessionId::new(id),
            workspace: nixxa_contracts::WorkspaceInfo { name: "w".into(), root },
            account: AccountRef::new("anthropic", "default"),
            started_at: Timestamp(0),
            first_message: Some(format!("start of {id}")),
        }
    }

    #[test]
    fn ctrl_s_lists_sessions_enter_resumes_and_esc_closes() {
        let mut app = App::new(false);
        app.root = std::env::temp_dir().join("here");
        app.session = Some(SessionId::new("now"));
        assert_eq!(app.handle_key(ctrl('s')), vec![Effect::ListSessions]);
        app.sessions_listed(Ok(vec![
            stored("now", app.root.clone()),
            stored("old", app.root.clone()),
            stored("away", std::env::temp_dir().join("there")),
        ]));
        type_text(&mut app, "start");
        assert!(app.input.is_empty(), "typing goes to the list, not the input");
        assert_eq!(app.handle_key(key(KeyCode::Char('x'))), vec![Effect::SearchSessions("startx".into())]);
        app.sessions_found(
            "startx",
            Ok(vec![nixxa_contracts::SearchHit { session: SessionId::new("away"), snippet: "…startx…".into() }]),
        );
        assert_eq!(app.handle_key(key(KeyCode::Enter)), vec![Effect::Resume(SessionId::new("away"))]);
        assert!(app.sessions.is_none(), "closed once chosen");

        app.handle_key(ctrl('s'));
        app.sessions_listed(Ok(vec![stored("now", app.root.clone())]));
        assert!(app.handle_key(key(KeyCode::Enter)).is_empty(), "the open session isn't resumed again");
        assert!(app.sessions.is_none() && app.notice.is_some());

        app.handle_key(ctrl('s'));
        assert!(app.handle_key(key(KeyCode::Esc)).is_empty());
        assert!(app.sessions.is_none());
    }

    #[test]
    fn the_session_list_replays_and_exports_without_resuming() {
        let mut app = App::new(false);
        app.root = std::env::temp_dir().join("here");
        app.handle_key(ctrl('s'));
        app.sessions_listed(Ok(vec![stored("old", app.root.clone())]));
        assert_eq!(app.handle_key(ctrl('v')), vec![Effect::LoadReplay(SessionId::new("old"))]);
        assert!(app.sessions.is_none(), "the list closes for the replay");
        // Export keeps the list open.
        app.handle_key(ctrl('s'));
        app.sessions_listed(Ok(vec![stored("old", app.root.clone())]));
        assert_eq!(app.handle_key(ctrl('e')), vec![Effect::Export(SessionId::new("old"))]);
        assert!(app.sessions.is_some());
        app.handle_key(key(KeyCode::Esc));
        // The replay is read-only: it is shown, stepped, and closed, with no effect ever.
        let record = nixxa_contracts::SessionRecord {
            info: stored("old", app.root.clone()),
            messages: vec![Message::text(Role::User, "hi", Timestamp(0))],
            actions: vec![],
        };
        app.replayed(Ok(record));
        assert!(app.replay.is_some());
        assert!(app.handle_key(key(KeyCode::Char('j'))).is_empty());
        app.handle_key(key(KeyCode::Esc));
        assert!(app.replay.is_none());
        app.replayed(Err("gone".into()));
        assert!(app.notice.as_deref().unwrap().contains("Couldn't read"));
        app.exported(Ok("Exported".into()));
        assert_eq!(app.notice.as_deref(), Some("Exported"));
        app.exported(Err("no room".into()));
        assert_eq!(app.notice.as_deref(), Some("The export failed: no room"));
    }

    #[test]
    fn slash_export_exports_the_open_session_and_slash_replay_opens_the_list() {
        let mut app = App::new(false);
        type_text(&mut app, "/export");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.notice.as_deref().unwrap().contains("No session to export"));
        app.session = Some(SessionId::new("now"));
        type_text(&mut app, "/export");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), vec![Effect::Export(SessionId::new("now"))]);
        type_text(&mut app, "/replay");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), vec![Effect::ListSessions]);
        assert!(app.sessions.is_some());
    }

    #[test]
    fn starting_over_forgets_the_session_on_screen() {
        let mut app = App::new(false);
        app.apply(Event::Message { turn: turn(), message: Message::text(Role::User, "hi", Timestamp(0)) });
        app.apply(Event::ActionProposed { turn: turn(), request: request("a") });
        app.apply(Event::TurnStarted { turn: turn() });
        app.start_over();
        assert!(app.conversation.is_empty() && app.activity.is_empty() && !app.busy && app.session.is_none());
    }

    #[test]
    fn a_paste_goes_to_the_input_otherwise() {
        let mut app = App::new(true);
        app.paste("line one\r\nline two");
        assert_eq!(app.input, "line one\nline two");
    }

    #[test]
    fn a_failed_turn_discards_its_half_streamed_answer() {
        let mut app = App::new(true);
        app.apply(Event::TurnStarted { turn: turn() });
        app.apply(Event::TextDelta { turn: turn(), text: "I will".into() });
        app.apply(Event::Error {
            turn: Some(turn()),
            message: "provider error: the model declined this request".into(),
        });
        app.apply(Event::TurnDone { turn: turn() });
        assert_eq!(
            app.conversation,
            vec![Entry { speaker: Speaker::Error, text: "provider error: the model declined this request".into() }]
        );
    }

    #[test]
    fn enter_sends_the_input_and_clears_it() {
        let mut app = App::new(true);
        type_text(&mut app, "hi");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), vec![Effect::Send(Command::UserMessage("hi".into()))]);
        assert!(app.input.is_empty());
        assert!(app.handle_key(key(KeyCode::Enter)).is_empty(), "blank input is not sent");
    }

    #[test]
    fn a_message_sent_during_a_turn_shows_as_queued_until_its_turn_starts() {
        let mut app = App::new(true);
        app.apply(Event::TurnStarted { turn: turn() });
        type_text(&mut app, "next");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.queued, ["next"]);
        app.apply(Event::TurnDone { turn: turn() });
        app.apply(Event::TurnStarted { turn: TurnId::new("turn-1") });
        app.apply(Event::Message {
            turn: TurnId::new("turn-1"),
            message: Message::text(Role::User, "next", Timestamp(0)),
        });
        assert!(app.queued.is_empty());
        assert_eq!(app.conversation, vec![Entry { speaker: Speaker::User, text: "next".into() }]);
    }

    /// Regression (PR #7 review, B1): an unhandled ctrl shortcut must not type its letter.
    #[test]
    fn ctrl_shortcuts_do_not_type_but_altgr_does() {
        let mut app = App::new(true);
        app.handle_key(ctrl('a'));
        app.handle_key(ctrl('x'));
        assert_eq!(app.input, "", "ctrl-a and ctrl-x type nothing");
        let altgr = KeyEvent::new(KeyCode::Char('@'), KeyModifiers::CONTROL | KeyModifiers::ALT);
        app.handle_key(altgr);
        assert_eq!(app.input, "@", "AltGr (ctrl+alt on Windows) still types");

        app.open_setup(false);
        app.handle_key(key(KeyCode::Char('1')));
        app.handle_key(ctrl('x'));
        assert_eq!(key_form(&app).masked(), "", "nor in the key field");
        app.handle_key(KeyEvent::new(KeyCode::Char('{'), KeyModifiers::CONTROL | KeyModifiers::ALT));
        assert_eq!(key_form(&app).masked(), "•");
    }

    /// D-077: the user sees what their message will have replaced before sending, and chooses,
    /// one by one, to send a secret as it is.
    #[test]
    fn secrets_in_the_message_are_shown_and_can_be_sent_one_by_one() {
        let mut app = App::new(false);
        app.scrubber = Some(Arc::new(Scrubber::with_key([5; 32])));
        let (id, secret) = ("AKIAIOSFODNN7EXAMPLE", "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY");
        type_text(&mut app, &format!("use {id} and {secret}"));
        let found = app.input_secrets();
        assert_eq!(found.iter().map(|f| f.kind.as_str()).collect::<Vec<_>>(), ["aws-access-key", "aws-secret-key"]);
        let alt = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT);
        app.handle_key(alt('2'));
        assert_eq!(app.send_anyway, [found[1].placeholder.clone()]);
        app.handle_key(alt('1'));
        app.handle_key(alt('1'));
        assert_eq!(app.send_anyway, [found[1].placeholder.clone()], "alt+1 twice: back to replaced");
        app.handle_key(alt('9'));
        assert!(app.input.ends_with('9'), "no ninth secret: alt+9 types as before");
        app.input.pop();
        let effects = app.handle_key(key(KeyCode::Enter));
        let [Effect::Send(Command::UserMessage(message))] = &effects[..] else { panic!("{effects:?}") };
        assert_eq!(message.send_anyway, [found[1].placeholder.clone()]);
        assert!(!message.from_terminal);
        assert!(app.send_anyway.is_empty(), "the choice was for that message only");
    }

    #[test]
    fn a_message_with_shared_terminal_lines_says_so() {
        let mut app = App::new(false);
        app.shared = true;
        type_text(&mut app, "look");
        let effects = app.handle_key(key(KeyCode::Enter));
        let [Effect::Send(Command::UserMessage(message))] = &effects[..] else { panic!("{effects:?}") };
        assert!(message.from_terminal);
        assert!(!app.shared);
    }

    #[test]
    fn each_redaction_is_told_in_the_conversation_and_the_activity_pane() {
        let mut app = App::new(false);
        app.apply(Event::SecretRedacted {
            turn: None,
            kind: "aws-access-key".into(),
            source: RedactionSource::FileRead { path: ".env".into() },
            placeholder: "‹secret:aws-access-key#3f2a›".into(),
            sent: false,
        });
        app.apply(Event::SecretRedacted {
            turn: None,
            kind: "github-token".into(),
            source: RedactionSource::UserMessage,
            placeholder: "‹secret:github-token#0b1c›".into(),
            sent: true,
        });
        let said: Vec<&str> = app.conversation.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(
            said[0],
            "Redacted a aws-access-key in `.env`: the agent sees ‹secret:aws-access-key#3f2a› instead."
        );
        assert!(said[1].starts_with("Sent a github-token in your message as it is, as you chose"), "{}", said[1]);
    }

    #[test]
    fn alt_enter_adds_a_newline() {
        let mut app = App::new(true);
        type_text(&mut app, "a");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        type_text(&mut app, "b");
        assert_eq!(app.input, "a\nb");
    }

    #[test]
    fn streamed_text_is_replaced_by_the_final_message() {
        let mut app = App::new(true);
        app.apply(Event::TurnStarted { turn: turn() });
        app.apply(Event::TextDelta { turn: turn(), text: "Hel".into() });
        app.apply(Event::TextDelta { turn: turn(), text: "lo".into() });
        assert_eq!(app.streaming.as_deref(), Some("Hello"));
        app.apply(Event::Message { turn: turn(), message: Message::text(Role::Agent, "Hello", Timestamp(0)) });
        app.apply(Event::TurnDone { turn: turn() });
        assert_eq!(app.conversation, vec![Entry { speaker: Speaker::Agent, text: "Hello".into() }]);
        assert!(!app.busy);
    }

    #[test]
    fn unfinished_streamed_text_is_kept_when_the_turn_ends() {
        let mut app = App::new(true);
        app.apply(Event::TurnStarted { turn: turn() });
        app.apply(Event::TextDelta { turn: turn(), text: "Hold on".into() });
        app.apply(Event::TurnDone { turn: turn() });
        assert_eq!(app.conversation, vec![Entry { speaker: Speaker::Agent, text: "Hold on".into() }]);
    }

    /// The thinking line's dots cycle and its seconds count from the turn's start (D-197).
    #[test]
    fn the_thinking_line_counts_seconds_and_moves_its_dots() {
        assert_eq!(thinking_dots(0), ".");
        assert_eq!(thinking_dots(1), "..");
        assert_eq!(thinking_dots(2), "...");
        assert_eq!(thinking_dots(3), ".", "the dots wrap around");
        let now = Instant::now();
        let mut app = App::new(false);
        assert_eq!(app.thinking_line(now), None, "nothing runs yet");
        app.apply(Event::TurnStarted { turn: turn() });
        app.turn_started = Some(now - Duration::from_secs(12));
        assert_eq!(app.thinking_line(now).as_deref(), Some("+ Thinking. 12s"));
        app.spinner = 2;
        assert_eq!(app.thinking_line(now).as_deref(), Some("+ Thinking... 12s"));
        // The reasoning streams into the line, which expands with its key or a click on its row.
        app.apply(Event::ReasoningDelta { turn: turn(), text: "weighing ".into() });
        app.apply(Event::ReasoningDelta { turn: turn(), text: "it".into() });
        assert_eq!(app.reasoning, "weighing it");
        assert!(app.thinking_line(now).is_some_and(|line| line.starts_with("+ Thinking")));
        app.fold_thinking();
        assert!(app.thinking_line(now).is_some_and(|line| line.starts_with("- Thinking")));
        app.fold_thinking();
        app.thinking_row = Some(5);
        app.click(4);
        assert!(!app.thinking_open, "a click elsewhere does nothing");
        app.click(5);
        assert!(app.thinking_open, "a click on the line expands it");
        // The first answer text ends it.
        app.apply(Event::TextDelta { turn: turn(), text: "Hi".into() });
        assert_eq!(app.thinking_line(now), None);
        // Reasoning again after some answer brings it back, as a paragraph of its own (D-204).
        app.apply(Event::ReasoningDelta { turn: turn(), text: "again".into() });
        assert!(app.thinking_line(now).is_some());
        assert_eq!(app.reasoning, "weighing it\n\nagain");
        app.apply(Event::TextDelta { turn: turn(), text: " there".into() });
        assert_eq!(app.thinking_line(now), None);
        // Blank text is no answer yet.
        app.streaming = None;
        app.apply(Event::TextDelta { turn: turn(), text: "\n\n".into() });
        assert!(app.thinking_line(now).is_some());
        // So does the turn's end, and a failed turn, and the reasoning goes with it.
        app.streaming = None;
        app.apply(Event::TurnDone { turn: turn() });
        assert_eq!(app.thinking_line(now), None);
        assert!(app.reasoning.is_empty() && !app.thinking_open);
        app.apply(Event::TurnStarted { turn: turn() });
        app.turn_started = Some(now - Duration::from_secs(3));
        app.apply(Event::Error { turn: Some(turn()), message: "boom".into() });
        assert_eq!(app.thinking_line(now), None);
    }

    #[test]
    fn actions_move_through_their_states() {
        let mut app = App::new(true);
        app.apply(Event::ActionProposed { turn: turn(), request: request("a1") });
        assert_eq!(app.activity[0].state, ActivityState::Proposed);
        app.apply(Event::ApprovalNeeded { turn: turn(), request: request("a1"), reason: "r".into() });
        assert_eq!(app.activity[0].state, ActivityState::Asking);
        app.apply(Event::ActionStarted { turn: turn(), action_id: ActionId::new("a1") });
        assert_eq!(app.activity[0].state, ActivityState::Running);
        app.apply(Event::ActionFinished {
            turn: turn(),
            observation: Observation::new(ActionId::new("a1"), Outcome::Written { bytes: 1 }),
        });
        assert_eq!(app.activity[0].state, ActivityState::Done);
        app.apply(Event::ActionProposed { turn: turn(), request: request("a2") });
        app.apply(Event::ActionFinished { turn: turn(), observation: Observation::denied(ActionId::new("a2"), "no") });
        assert_eq!(app.activity[1].state, ActivityState::Denied);
    }

    #[test]
    fn source_status_updates_in_place() {
        let mut app = App::new(true);
        let source = |status| SourceInfo { id: SourceId::new("notes"), name: "Notes".into(), status };
        app.apply(Event::SourceStatus { source: source(SourceStatus::Missing) });
        app.apply(Event::SourceStatus { source: source(SourceStatus::Ready) });
        assert_eq!(app.sources, vec![source(SourceStatus::Ready)]);
    }

    #[test]
    fn usage_cost_adds_up() {
        let mut app = App::new(true);
        let usage = Usage { input_tokens: 1, output_tokens: 1, cached_tokens: 0, cost_micro_usd: Some(1_500) };
        let account = AccountRef::new("p", "a");
        app.apply(Event::Usage { account: account.clone(), usage });
        app.apply(Event::Usage { account, usage });
        assert_eq!(app.cost_micro_usd, 3_000);
    }

    #[test]
    fn usage_fills_the_token_meter() {
        let mut app = App::new(true);
        let account = AccountRef::new("p", "a");
        let usage = Usage { input_tokens: 1_200, output_tokens: 30, cached_tokens: 1_000, cost_micro_usd: Some(1) };
        app.apply(Event::Usage { account: account.clone(), usage });
        app.apply(Event::Usage { account, usage: Usage { input_tokens: 800, ..usage } });
        assert_eq!(app.tokens.input, 2_000);
        assert_eq!(app.tokens.output, 60);
        assert_eq!(app.tokens.cached, 2_000);
        assert_eq!(app.tokens.last_input, 800, "the latest step's input, not the sum");
        // A new session starts the meter over.
        app.start_over();
        assert_eq!(app.tokens, TokenMeter::default());
    }

    #[test]
    fn ctrl_l_shows_and_hides_the_left_pane() {
        let mut app = App::new(true);
        assert!(!app.sidebar);
        assert!(app.handle_key(ctrl('l')).is_empty());
        assert!(app.sidebar);
        // Over an approval prompt too: it only shows or hides.
        let (prompt, _answer) = crate::ports::PendingApproval::for_test(request("a1"), "r");
        app.ask(prompt);
        assert!(app.approval().is_some());
        assert!(app.handle_key(ctrl('l')).is_empty());
        assert!(!app.sidebar);
    }

    #[test]
    fn ctrl_c_interrupts_a_busy_turn_and_twice_quits() {
        let mut app = App::new(true);
        app.apply(Event::TurnStarted { turn: turn() });
        assert_eq!(app.handle_key(ctrl_c()), vec![Effect::Send(Command::Interrupt)]);
        assert_eq!(app.handle_key(ctrl_c()), vec![Effect::Quit]);
    }

    #[test]
    fn ctrl_c_when_idle_only_warns_first() {
        let mut app = App::new(true);
        assert!(app.handle_key(ctrl_c()).is_empty());
        assert_eq!(app.notice.as_deref(), Some("press ctrl-c again to quit"));
        app.handle_key(key(KeyCode::Char('x')));
        assert!(app.handle_key(ctrl_c()).is_empty(), "another key resets the double press");
    }

    #[test]
    fn the_chosen_action_follows_the_newest_until_moved() {
        let mut app = App::new(true);
        app.focus = Focus::Conversation;
        app.apply(Event::ActionProposed { turn: turn(), request: request("a1") });
        app.apply(Event::ActionProposed { turn: turn(), request: request("a2") });
        assert_eq!(app.selected(), Some(1));
        assert!(!app.selected_explicitly());
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.selected(), Some(1), "the first press chooses the newest");
        assert!(app.selected_explicitly());
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.selected(), Some(0));
        app.apply(Event::ActionProposed { turn: turn(), request: request("a3") });
        assert_eq!(app.selected(), Some(0), "a moved selection stays put");
        app.handle_key(key(KeyCode::End));
        app.apply(Event::ActionProposed { turn: turn(), request: request("a4") });
        assert_eq!(app.selected(), Some(3));
    }

    #[test]
    fn pgup_scrolls_the_transcript_from_the_message_box_and_home_from_the_transcript() {
        let mut app = App::new(true);
        // The message box keeps the keys, but pgup/pgdn scroll what is above it.
        app.handle_key(key(KeyCode::PageUp));
        assert_eq!(app.scroll_back, 10);
        app.handle_key(key(KeyCode::PageUp));
        assert_eq!(app.scroll_back, 20);
        app.handle_key(key(KeyCode::PageDown));
        assert_eq!(app.scroll_back, 10);
        // Typing still goes to the message, without losing the place read.
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!((app.input.as_str(), app.scroll_back), ("x", 10));
        // Home is the top, End the newest and the bottom, in the transcript.
        app.focus = Focus::Conversation;
        app.handle_key(key(KeyCode::Home));
        assert_eq!(app.scroll_back, usize::MAX, "clamped to the top when drawn");
        app.handle_key(key(KeyCode::End));
        assert_eq!(app.scroll_back, 0);
    }

    #[test]
    fn the_wheel_scrolls_the_chat_and_the_terminal_pane() {
        let mut app = App::new(true);
        app.wheel(true);
        assert_eq!(app.scroll_back, 3);
        app.wheel(true);
        assert_eq!(app.scroll_back, 6);
        app.wheel(false);
        assert_eq!(app.scroll_back, 3);
        app.wheel(false);
        app.wheel(false);
        assert_eq!(app.scroll_back, 0, "never past the bottom");
        // Over the terminal, the wheel scrolls its scrollback, not the chat behind it.
        app.terminal.shown = true;
        for i in 0..40 {
            app.terminal.feed(format!("line {i}\r\n").as_bytes());
        }
        app.wheel(true);
        assert_eq!((app.scroll_back, app.terminal.scrolled()), (0, 3));
        app.wheel(false);
        assert_eq!(app.terminal.scrolled(), 0);
    }

    #[test]
    fn ctrl_n_opens_the_network_settings_and_keys_go_to_them() {
        let mut app = App::new(false);
        app.apply(Event::SandboxStatus {
            capabilities: nixxa_contracts::SandboxCapabilities {
                backend: "fake".into(),
                isolated: false,
                network: NetworkAccess::default(),
                jobs: false,
                terminal: true,
                checkpoints: false,
                lsp: false,
                services: false,
                actions: Vec::new(),
            },
        });
        assert!(app.handle_key(ctrl('n')).is_empty());
        assert!(app.network.open);
        assert_eq!(app.handle_key(key(KeyCode::Char('2'))), vec![Effect::SetNetwork(NetworkPolicy::Allow(Vec::new()))]);
        assert!(app.input.is_empty(), "keys don't reach the input");
        assert!(app.handle_key(key(KeyCode::Char('3'))).is_empty(), "Open waits for a second press");
        assert_eq!(app.handle_key(key(KeyCode::Char('3'))), vec![Effect::SetNetwork(NetworkPolicy::Open)]);
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.network.open);
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(app.input, "x");
    }

    #[test]
    fn m_cycles_every_mode_and_leaves_locked() {
        let mut app = App::new(false);
        app.focus = Focus::Conversation;
        assert_eq!(app.mode, ApprovalMode::Ask);
        assert_eq!(
            app.handle_key(key(KeyCode::Char('m'))),
            vec![Effect::Send(nixxa_controller::Command::Mode(ApprovalMode::Plan))]
        );
        app.handle_key(key(KeyCode::Char('m')));
        app.handle_key(key(KeyCode::Char('m')));
        assert_eq!(app.mode, ApprovalMode::Locked);
        app.handle_key(key(KeyCode::Char('m')));
        assert_eq!(app.mode, ApprovalMode::Ask, "m leaves LOCKED too");
        // Shift-tab can't.
        app.mode = ApprovalMode::Locked;
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.mode, ApprovalMode::Locked);
        // In the input, m is a letter.
        app.focus = Focus::Input;
        app.handle_key(key(KeyCode::Char('m')));
        assert_eq!(app.input, "m");
    }

    #[test]
    fn m_into_auto_in_this_directory_needs_a_second_press_in_time() {
        let mut app = App::new(true);
        app.here = true;
        app.mode = ApprovalMode::Plan;
        app.focus = Focus::Conversation;
        assert!(app.handle_key(key(KeyCode::Char('m'))).is_empty(), "the first press only asks");
        assert_eq!(app.mode, ApprovalMode::Plan);
        assert!(!app.auto.is_on());
        assert!(app.notice.as_deref().unwrap().contains("confirm"));
        assert_eq!(
            app.handle_key(key(KeyCode::Char('m'))),
            vec![Effect::Send(nixxa_controller::Command::Mode(ApprovalMode::Auto))],
            "confirmed"
        );
        assert!(app.auto.is_on());

        // Too late, or another key in between: it asks again.
        let now = Instant::now();
        app.mode = ApprovalMode::Plan;
        app.cycle_mode(now);
        app.cycle_mode(now + CONFIRM_AUTO_WINDOW + Duration::from_millis(1));
        assert_eq!(app.mode, ApprovalMode::Plan, "too late");
        app.confirm_auto_until = None;
        app.handle_key(key(KeyCode::Char('m')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('m')));
        assert_eq!(app.mode, ApprovalMode::Plan, "the confirmation was cancelled by the other key");
    }

    #[tokio::test]
    async fn entering_locked_refuses_a_prompt_still_open() {
        use crate::ports::{TuiApprovals, UiEvent};
        use nixxa_contracts::ApprovalPort;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(true);
        let approvals = std::sync::Arc::new(TuiApprovals::new(tx, app.auto.clone()));
        app.apply(Event::ActionProposed { turn: turn(), request: request("a1") });
        let asking = {
            let approvals = approvals.clone();
            tokio::spawn(async move { approvals.ask(&request("a1"), "why", nixxa_contracts::Asking::Always).await })
        };
        let Some(UiEvent::Approval(prompt)) = rx.recv().await else { panic!("expected a prompt") };
        app.ask(prompt);
        app.mode = ApprovalMode::Auto;
        app.focus = Focus::Conversation;
        app.handle_key(key(KeyCode::Char('m')));
        assert_eq!(app.mode, ApprovalMode::Locked);
        assert!(matches!(asking.await.unwrap(), Verdict::Deny(reason) if reason.contains("LOCKED")));
        assert!(app.approval().is_none(), "no prompt is left to a y");
    }

    #[test]
    fn closing_a_busy_tab_needs_a_second_press() {
        let mut app = App::new(false);
        let now = Instant::now();
        assert!(app.may_close_tab(now), "an idle tab closes at once");
        app.busy = true;
        assert!(!app.may_close_tab(now), "a busy tab asks first");
        assert!(app.notice.as_deref().unwrap_or("").contains("ctrl-w again"), "{:?}", app.notice);
        assert!(app.may_close_tab(now + Duration::from_secs(1)), "a second press within the window closes");
        assert!(
            !app.may_close_tab(now + CONFIRM_AUTO_WINDOW + Duration::from_secs(1)),
            "after the window it asks again"
        );
    }

    #[test]
    fn a_tabs_title_is_its_first_request_then_its_session() {
        let mut app = App::new(false);
        assert_eq!(app.tab_title(), "new");
        app.session = Some(SessionId::new("s1"));
        assert_eq!(app.tab_title(), "s1");
        app.conversation.push(Entry { speaker: Speaker::User, text: "fix the parser\nand the lexer".into() });
        assert_eq!(app.tab_title(), "fix the parser");
        let long = "x".repeat(60);
        app.conversation.push(Entry { speaker: Speaker::User, text: long });
        assert_eq!(app.tab_title(), "fix the parser", "the first request names it");
        app.conversation.remove(0);
        assert_eq!(app.tab_title().chars().count(), 41, "cut to 40 and an ellipsis");
    }

    #[test]
    fn ctrl_k_opens_the_knowledge_panel_and_space_turns_a_source_off_for_the_session() {
        let mut app = App::new(false);
        for (id, status) in
            [("notes", nixxa_contracts::SourceStatus::Ready), ("vault", nixxa_contracts::SourceStatus::Missing)]
        {
            app.apply(Event::SourceStatus { source: SourceInfo { id: SourceId::new(id), name: id.into(), status } });
        }
        let sources = Arc::new(nixxa_knowledge::Sources::new(vec![
            Arc::new(nixxa_knowledge::fake::FakeKnowledge) as Arc<dyn nixxa_contracts::Knowledge>
        ]));
        app.knowledge_details.insert(SourceId::new("notes"), "/somewhere".into());
        app.knowledge_sources = Some(Arc::clone(&sources));
        assert!(app.handle_key(ctrl('k')).is_empty());
        assert!(app.knowledge.is_some(), "ctrl-k opens the panel");
        app.handle_key(key(KeyCode::Char(' ')));
        assert!(!sources.is_enabled(&SourceId::new("notes")), "space turned notes off in the shared set");
        assert!(app.knowledge.as_ref().unwrap().rows[1].enabled, "vault is untouched");
        app.handle_key(key(KeyCode::Char(' ')));
        assert!(sources.is_enabled(&SourceId::new("notes")), "and back on");
        app.handle_key(key(KeyCode::Esc));
        assert!(app.knowledge.is_none(), "esc closes the panel");
    }

    #[test]
    fn slash_mcp_opens_the_mcp_panel_and_space_turns_a_server_off_for_the_session() {
        let mut app = App::new(false);
        app.mcp = vec!["vault-server".into(), "notes-server".into()];
        for (id, status) in [
            ("notes-server", nixxa_contracts::SourceStatus::Ready),
            ("vault-server", nixxa_contracts::SourceStatus::Error("down".into())),
        ] {
            app.apply(Event::SourceStatus { source: SourceInfo { id: SourceId::new(id), name: id.into(), status } });
        }
        let sources = Arc::new(nixxa_knowledge::Sources::new(vec![
            Arc::new(nixxa_knowledge::fake::FakeKnowledge) as Arc<dyn nixxa_contracts::Knowledge>
        ]));
        app.knowledge_sources = Some(Arc::clone(&sources));
        type_text(&mut app, "/mcp");
        assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
        let view = app.mcp_view.as_ref().expect("/mcp opens the panel");
        assert_eq!(
            view.rows.iter().map(|row| row.name.as_str()).collect::<Vec<_>>(),
            ["notes-server", "vault-server"],
            "sorted by name"
        );
        app.handle_key(key(KeyCode::Char(' ')));
        assert!(
            !sources.is_enabled(&SourceId::new("notes-server")),
            "space turned the chosen server off in the shared set"
        );
        assert!(sources.is_enabled(&SourceId::new("vault-server")), "the other one is untouched");
        app.handle_key(key(KeyCode::Esc));
        assert!(app.mcp_view.is_none(), "esc closes the panel");
    }

    #[test]
    fn an_applied_policy_is_noted_in_the_session_and_a_refused_one_is_undone() {
        let mut app = App::new(false);
        app.apply(Event::SandboxStatus {
            capabilities: nixxa_contracts::SandboxCapabilities {
                backend: "bubblewrap".into(),
                isolated: true,
                network: NetworkAccess::default(),
                jobs: true,
                terminal: true,
                checkpoints: false,
                lsp: false,
                services: false,
                actions: Vec::new(),
            },
        });
        let effects = app.network_set(Ok(NetworkPolicy::Open));
        assert_eq!(
            effects,
            vec![Effect::Send(Command::Note("The user opened the network to every public host.".into()))]
        );
        assert_eq!(app.sandbox.as_ref().unwrap().network, NetworkAccess::Controlled(NetworkPolicy::Open));
        app.network.mode = Mode::Allow;
        assert!(app.network_set(Err("the network proxy can't start: no room".into())).is_empty());
        assert_eq!(app.network.mode, Mode::Open, "back to what the sandbox applies");
        assert!(app.network.error.as_deref().is_some_and(|e| e.contains("no room")));
        assert_eq!(app.sandbox.as_ref().unwrap().network, NetworkAccess::Controlled(NetworkPolicy::Open));
    }

    #[test]
    fn tab_cycles_focus() {
        let mut app = App::new(true);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Conversation);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Input);
    }

    #[test]
    fn shift_tab_cycles_ask_plan_auto() {
        let mut app = App::new(true);
        assert_eq!(app.mode, ApprovalMode::Ask, "an app the harness gave no start mode yet is in Ask");
        assert!(!app.auto.is_on());
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.mode, ApprovalMode::Plan);
        assert!(!app.auto.is_on());
        app.handle_key(key(KeyCode::BackTab));
        // in non-here (sandboxed) place, Plan -> Auto directly
        assert_eq!(app.mode, ApprovalMode::Auto);
        assert!(app.auto.is_on(), "the approval port sees it");
        assert_eq!(app.focus, Focus::Input, "shift-tab no longer moves focus");
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.mode, ApprovalMode::Ask);
        assert!(!app.auto.is_on());
    }

    #[test]
    fn auto_in_this_directory_needs_a_second_press_in_time() {
        let mut app = App::new(true);
        app.here = true;
        let now = Instant::now();
        app.toggle_mode(now);
        assert_eq!(app.mode, ApprovalMode::Plan, "Plan needs no confirmation: it only reads");
        app.toggle_mode(now);
        assert_eq!(app.mode, ApprovalMode::Plan, "the first press only asks");
        assert!(app.notice.as_deref().unwrap().contains("confirm"));
        app.toggle_mode(now + CONFIRM_AUTO_WINDOW + Duration::from_millis(1));
        assert_eq!(app.mode, ApprovalMode::Plan, "too late: that press asks again");
        app.toggle_mode(now + CONFIRM_AUTO_WINDOW + Duration::from_secs(1));
        assert_eq!(app.mode, ApprovalMode::Auto, "confirmed in time");
        assert!(app.auto.is_on());

        // Another key in between cancels the confirmation.
        app.toggle_mode(now);
        app.toggle_mode(now);
        assert_eq!(app.mode, ApprovalMode::Plan);
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.mode, ApprovalMode::Plan, "asks");
        app.handle_key(key(KeyCode::Char('x')));
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.mode, ApprovalMode::Plan, "the confirmation was cancelled by the other key");
        assert!(!app.auto.is_on());
    }

    #[test]
    fn locked_stays_locked_and_every_switch_tells_the_controller() {
        let mut app = App::new(true);
        app.mode = ApprovalMode::Locked;
        app.toggle_mode(Instant::now());
        assert_eq!(app.mode, ApprovalMode::Locked);
        assert!(app.notice.as_deref().unwrap().contains("LOCKED"));
        let mut app = App::new(true);
        assert_eq!(
            app.handle_key(key(KeyCode::BackTab)),
            vec![Effect::Send(Command::Mode(ApprovalMode::Plan))],
            "the controller offers only reading from the next step"
        );
    }

    fn a_plan() -> nixxa_contracts::Plan {
        nixxa_contracts::Plan {
            summary: "Fix the test".into(),
            steps: vec![nixxa_contracts::PlanStep::Exec {
                id: "s1".into(),
                command: "cargo test".into(),
                cwd: None,
                timeout_ms: None,
                expect: None,
                expect_failure: false,
            }],
        }
    }

    #[tokio::test]
    async fn a_plan_is_answered_from_its_view_never_by_auto() {
        use crate::ports::{TuiApprovals, UiEvent};
        use nixxa_contracts::{ApprovalPort, PlanVerdict};

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(true);
        app.auto.set(true);
        let approvals = std::sync::Arc::new(TuiApprovals::new(tx, app.auto.clone()));
        let asking = {
            let approvals = approvals.clone();
            tokio::spawn(async move { approvals.ask_plan(&a_plan()).await })
        };
        let Some(UiEvent::PlanApproval(prompt)) = rx.recv().await else { panic!("Auto doesn't answer a plan") };
        app.ask_plan(prompt);
        // Typing goes to the view, not the message input.
        app.handle_key(key(KeyCode::Char('f')));
        for c in "smaller".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(asking.await.unwrap(), PlanVerdict::Feedback("smaller".into()));
        assert!(app.plan.is_none() && app.input.is_empty());
    }

    #[test]
    fn plan_and_check_events_are_shown_and_notified_when_away() {
        let mut app = App::new(true);
        app.notifications.channels = crate::notify::Channels::Bell;
        app.focus_changed(false);
        app.apply(Event::PlanProposed { turn: turn(), plan: a_plan() });
        app.apply(Event::PlanEnded {
            turn: turn(),
            outcome: nixxa_contracts::PlanOutcome::Stopped {
                step: "s1".into(),
                why: "`cargo test` exited with 101".into(),
            },
        });
        app.apply(Event::CheckRun {
            turn: turn(),
            command: "cargo test".into(),
            exit_code: Some(101),
            duration_ms: 40,
            output: "test x ... FAILED".into(),
        });
        app.apply(Event::ChecksEnded {
            turn: turn(),
            outcome: ChecksOutcome::StillFailing {
                failing: vec!["cargo test".into()],
                why: "the budget is spent".into(),
            },
        });
        let shown: Vec<String> = app.happenings.iter().map(|(_, h)| format!("{h:?}")).collect();
        assert!(shown[0].contains("Fix the test") && shown[1].contains("stopped at s1"), "{shown:?}");
        assert!(shown[2].contains("still failing: the budget is spent"), "{shown:?}");
        let check = app.activity.last().unwrap();
        assert!(check.request.id.as_str().starts_with("check-") && check.state == ActivityState::Failed);
        assert_eq!(app.checks_status, Some(("checks: failing".into(), false)));
        assert_eq!(app.take_alerts().len(), 2, "the plan's end and the checks' end, while away");
    }

    #[test]
    fn checks_run_only_once_confirmed_and_ask_again_when_they_change() {
        let checks = |command: &str| crate::checks::Checks {
            commands: vec![command.to_string()],
            from: "Cargo.toml".into(),
            fingerprint: command.to_string(),
        };
        let mut app = App::new(true);
        assert_eq!(
            app.checks_found(Some(checks("cargo test")), false),
            vec![Effect::Send(Command::Checks(Vec::new()))]
        );
        assert!(app.conversation.last().unwrap().text.contains("only once you confirm them"));
        assert_eq!(app.checks_found(Some(checks("cargo test")), false), Vec::new(), "said once");
        app.policy.open = true;
        assert_eq!(app.handle_key(key(KeyCode::Char('c'))), vec![Effect::ConfirmChecks]);
        assert_eq!(app.checks_confirmed(Ok(())), vec![Effect::Send(Command::Checks(vec!["cargo test".into()]))]);
        // Changed (an agent edited the script): off again until confirmed.
        assert_eq!(
            app.checks_found(Some(checks("cargo test --all")), false),
            vec![Effect::Send(Command::Checks(Vec::new()))]
        );
        assert!(app.conversation.last().unwrap().text.contains("checks changed"));
        app.here = true;
        app.checks_found(Some(checks("make")), false);
        assert!(app.conversation.last().unwrap().text.contains("real machine"));
    }

    #[tokio::test]
    async fn shift_tab_on_an_open_prompt_approves_it_and_switches_to_auto() {
        use crate::ports::{TuiApprovals, UiEvent};
        use nixxa_contracts::ApprovalPort;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(true);
        let approvals = std::sync::Arc::new(TuiApprovals::new(tx, app.auto.clone()));
        app.apply(Event::ActionProposed { turn: turn(), request: request("a1") });
        let asking = {
            let approvals = approvals.clone();
            tokio::spawn(async move { approvals.ask(&request("a1"), "why", nixxa_contracts::Asking::ByMode).await })
        };
        let Some(UiEvent::Approval(prompt)) = rx.recv().await else { panic!("expected a prompt") };
        app.ask(prompt);
        app.handle_key(key(KeyCode::BackTab)); // Ask -> Plan
        app.handle_key(key(KeyCode::BackTab)); // Plan -> Auto (approves open prompt)
        assert_eq!(asking.await.unwrap(), Verdict::Allow);
        assert!(app.approval().is_none());
        assert_eq!(app.mode, ApprovalMode::Auto);
        assert!(app.activity[0].auto_approved, "shown as auto-approved");

        // The next action doesn't prompt at all.
        app.apply(Event::ActionProposed { turn: turn(), request: request("a2") });
        assert_eq!(approvals.ask(&request("a2"), "why", nixxa_contracts::Asking::ByMode).await, Verdict::Allow);
        let Some(UiEvent::AutoApproved(id)) = rx.recv().await else { panic!("expected an auto-approval") };
        app.auto_approved(&id);
        assert!(app.activity[1].auto_approved);
    }

    #[tokio::test]
    async fn y_and_n_answer_the_prompt_and_other_keys_wait() {
        use crate::ports::{TuiApprovals, UiEvent};
        use nixxa_contracts::ApprovalPort;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let approvals = std::sync::Arc::new(TuiApprovals::new(tx, crate::ports::AutoApprove::default()));
        let mut app = App::new(true);

        for (answer, expected) in [('y', Verdict::Allow), ('n', Verdict::Deny("denied by the user".into()))] {
            let asking = {
                let approvals = approvals.clone();
                tokio::spawn(async move { approvals.ask(&request("a1"), "why", nixxa_contracts::Asking::ByMode).await })
            };
            let Some(UiEvent::Approval(prompt)) = rx.recv().await else { panic!("expected a prompt") };
            app.ask(prompt);
            app.handle_key(key(KeyCode::Char('x')));
            assert!(app.approval().is_some(), "other keys do not answer");
            assert!(app.input.is_empty(), "and do not reach the input");
            app.handle_key(key(KeyCode::Char(answer)));
            assert!(app.approval().is_none());
            assert_eq!(asking.await.unwrap(), expected);
        }
    }

    // ---- /undo (D-073) ----

    fn with_checkpoints() -> App {
        let mut app = App::new(false);
        app.apply(Event::SandboxStatus {
            capabilities: SandboxCapabilities {
                backend: "bubblewrap".into(),
                isolated: true,
                network: NetworkAccess::Controlled(NetworkPolicy::Off),
                jobs: true,
                terminal: true,
                checkpoints: true,
                lsp: false,
                services: false,
                actions: nixxa_contracts::SandboxActionKind::ALL.to_vec(),
            },
        });
        app
    }

    fn checkpoint(app: &mut App, id: &str, before: Option<&str>) {
        app.apply(Event::Checkpoint {
            turn: turn(),
            checkpoint: nixxa_contracts::CheckpointId::new(id),
            before: before.map(ActionId::new),
        });
    }

    /// One turn: the user's message, a checkpoint at its start, one action with its own.
    fn one_turn(app: &mut App) {
        app.apply(Event::TurnStarted { turn: turn() });
        app.apply(Event::Message { turn: turn(), message: Message::text(Role::User, "clean up", Timestamp(0)) });
        checkpoint(app, "c1", None);
        app.apply(Event::ActionProposed { turn: turn(), request: request("a1") });
        checkpoint(app, "c2", Some("a1"));
        app.apply(Event::TurnDone { turn: turn() });
    }

    #[test]
    fn ctrl_z_and_slash_undo_open_the_view_on_the_last_checkpoint() {
        let mut app = with_checkpoints();
        one_turn(&mut app);
        let effects = app.handle_key(ctrl('z'));
        assert_eq!(effects, vec![Effect::UndoDiff(nixxa_contracts::CheckpointId::new("c2"))]);
        let view = app.undo.as_ref().expect("open");
        assert_eq!(view.chosen().label, "before `exec ls`");
        assert_eq!(view.choices[1].label, "at the start of the turn for \"clean up\"");
        app.handle_key(key(KeyCode::Esc));
        assert!(app.undo.is_none());
        type_text(&mut app, "/undo");
        let effects = app.handle_key(key(KeyCode::Enter));
        assert_eq!(effects, vec![Effect::UndoDiff(nixxa_contracts::CheckpointId::new("c2"))], "not sent as a message");
        assert!(app.input.is_empty() && app.undo.is_some());
    }

    #[test]
    fn slash_index_asks_codegraph_to_index_and_is_not_a_message() {
        let mut app = App::new(false);
        type_text(&mut app, "/index");
        let effects = app.handle_key(key(KeyCode::Enter));
        assert_eq!(effects, vec![Effect::Index(SourceId::new("codegraph"))]);
        assert!(app.input.is_empty());
        assert!(app.notice.as_deref().unwrap().contains("Indexing this workspace with CodeGraph"));
    }

    #[test]
    fn slash_index_waits_for_the_running_turn_to_end() {
        let mut app = App::new(false);
        app.apply(Event::TurnStarted { turn: turn() });
        type_text(&mut app, "/index");
        assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
        assert!(app.notice.as_deref().unwrap().contains("works between turns"));
    }

    /// A folder of templates or skills, removed when the test ends.
    struct TempFolder(std::path::PathBuf);

    impl TempFolder {
        fn new(name: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "nixxa-app-{name}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, relative: &str, text: &str) {
            let path = self.0.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    impl Drop for TempFolder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn slash_modes_set_the_mode_and_tell_the_controller() {
        let mut app = App::new(false);
        for (typed, mode) in [("/plan", ApprovalMode::Plan), ("/auto", ApprovalMode::Auto), ("/ask", ApprovalMode::Ask)]
        {
            type_text(&mut app, typed);
            assert_eq!(app.handle_key(key(KeyCode::Enter)), vec![Effect::Send(Command::Mode(mode))], "{typed}");
            assert_eq!(app.mode, mode, "{typed}");
        }
    }

    #[test]
    fn slash_auto_in_this_directory_needs_a_second_auto() {
        let mut app = App::new(false);
        app.here = true;
        type_text(&mut app, "/auto");
        assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
        assert_eq!(app.mode, ApprovalMode::Ask, "the first /auto only asks");
        assert!(app.notice.as_deref().unwrap().contains("again"));
        type_text(&mut app, "/auto");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), vec![Effect::Send(Command::Mode(ApprovalMode::Auto))]);
        assert_eq!(app.mode, ApprovalMode::Auto);
    }

    #[test]
    fn slash_net_opens_the_network_settings_and_slash_help_lists_the_commands() {
        let mut app = App::new(false);
        type_text(&mut app, "/net");
        assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
        assert!(app.network.open);
        app.network.open = false;
        type_text(&mut app, "/help");
        assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
        let help = app.conversation.last().unwrap();
        for part in ["/plan", "/net", "/undo", "/index", "$ARGUMENTS"] {
            assert!(help.text.contains(part), "{part} in {}", help.text);
        }
    }

    #[test]
    fn a_user_command_expands_and_sends_its_template() {
        let folder = TempFolder::new("commands");
        folder.write("review.md", "Review $ARGUMENTS strictly.");
        let mut app = App::new(false);
        app.commands = crate::commands::Commands::read(Some(&folder.0), None);
        type_text(&mut app, "/review src/lib.rs");
        let effects = app.handle_key(key(KeyCode::Enter));
        match effects.as_slice() {
            [Effect::Send(Command::UserMessage(message))] => {
                assert_eq!(message.text, "Review src/lib.rs strictly.");
                assert!(message.send_anyway.is_empty() && !message.from_terminal);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_project_command_is_shown_and_asks_the_first_time_only() {
        let folder = TempFolder::new("commands");
        folder.write("deploy.md", "Deploy $ARGUMENTS.");
        let mut app = App::new(false);
        app.commands = crate::commands::Commands::read(None, Some(&folder.0));
        type_text(&mut app, "/deploy prod");
        assert!(app.handle_key(key(KeyCode::Enter)).is_empty(), "not run before the user says yes");
        assert!(
            app.conversation.iter().any(|entry| entry.text.contains("Deploy $ARGUMENTS.")),
            "shown first: {:?}, pending: {:?}",
            app.conversation,
            app.pending_command
        );
        let effects = app.handle_key(key(KeyCode::Char('y')));
        assert!(
            matches!(effects.as_slice(), [Effect::Send(Command::UserMessage(message))] if message.text == "Deploy prod.")
        );
        type_text(&mut app, "/deploy staging");
        let effects = app.handle_key(key(KeyCode::Enter));
        assert!(
            matches!(effects.as_slice(), [Effect::Send(Command::UserMessage(message))] if message.text == "Deploy staging."),
            "the second use doesn't ask: {effects:?}"
        );
    }

    #[test]
    fn a_project_command_is_skipped_on_n_and_an_unknown_slash_is_a_message() {
        let folder = TempFolder::new("commands");
        folder.write("deploy.md", "Deploy.");
        let mut app = App::new(false);
        app.commands = crate::commands::Commands::read(None, Some(&folder.0));
        type_text(&mut app, "/deploy");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.handle_key(key(KeyCode::Char('n'))).is_empty());
        assert!(app.pending_command.is_none());
        type_text(&mut app, "/no-such-command");
        let effects = app.handle_key(key(KeyCode::Enter));
        assert!(
            matches!(effects.as_slice(), [Effect::Send(Command::UserMessage(message))] if message.text == "/no-such-command"),
            "an unknown slash is still the user's text: {effects:?}"
        );
    }

    #[test]
    fn slash_skills_lists_and_approves_a_projects_skill() {
        let folder = TempFolder::new("skills");
        folder.write("deploy/SKILL.md", "---\nname: deploy\ndescription: Ship it.\n---\nSteps.\n");
        let skills = Arc::new(nixxa_knowledge::Skills::discover(vec![(folder.0.clone(), false)]));
        let mut app = App::new(false);
        app.skills = Some(skills.clone());
        type_text(&mut app, "/skills");
        assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
        let listed = &app.conversation.last().unwrap().text;
        assert!(listed.contains("deploy - Ship it. (this project's, not approved)"), "{listed}");
        type_text(&mut app, "/skills approve deploy");
        app.handle_key(key(KeyCode::Enter));
        assert!(!skills.list()[0].approved, "not before the user saw what it is");
        let shown = &app.conversation.last().unwrap().text;
        assert!(shown.contains("SKILL.md") && shown.contains("Steps."), "the file is shown: {shown}");
        app.handle_key(key(KeyCode::Char('y')));
        assert!(skills.list()[0].approved);
        assert!(app.conversation.last().unwrap().text.contains("approved for this session"));
    }

    #[test]
    fn the_command_popup_filters_shows_the_rest_and_completes() {
        let mut app = App::new(false);
        type_text(&mut app, "/pl");
        let completion = app.completion().expect("a completion");
        assert_eq!(completion.kind, Completing::Slash);
        assert_eq!(completion.hints[0].text, "/plan");
        assert_eq!(app.ghost().as_deref(), Some("an"));
        assert!(app.handle_key(key(KeyCode::Tab)).is_empty());
        assert_eq!(app.input, "/plan ");
        assert!(app.completion().is_none(), "done: nothing more to complete");
    }

    #[test]
    fn enter_runs_the_chosen_command_and_esc_hides_the_popup() {
        let mut app = App::new(false);
        type_text(&mut app, "/he");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.conversation.last().unwrap().text.contains("Commands:"));
        assert!(app.input.is_empty());

        type_text(&mut app, "/");
        assert!(app.completion().is_some());
        app.handle_key(key(KeyCode::Esc));
        assert!(app.popup().is_none(), "hidden");
        assert!(app.completion().is_some(), "the token is still there");
        type_text(&mut app, "p");
        assert!(app.popup().is_some(), "typing shows it again");
    }

    #[test]
    fn a_users_command_is_suggested_with_its_summary() {
        let folder = TempFolder::new("commands");
        folder.write("review.md", "Review the change.\n$ARGUMENTS");
        let mut app = App::new(false);
        app.commands = crate::commands::Commands::read(Some(&folder.0), None);
        type_text(&mut app, "/re");
        let hints = app.completion().unwrap().hints;
        assert!(
            hints.iter().any(|hint| hint.text == "/review" && hint.description.contains("Review the change.")),
            "{hints:?}"
        );
    }

    #[test]
    fn at_mentions_the_files_under_the_root_and_completes_one() {
        let folder = TempFolder::new("mentions");
        folder.write("src/main.rs", "");
        folder.write("notes.md", "");
        let mut app = App::new(false);
        type_text(&mut app, "look at @src/ma");
        assert!(app.popup().is_none(), "no root: nothing to mention");
        app.mentions_from(Some(folder.0.clone()));
        let completion = app.completion().expect("a completion");
        assert_eq!(completion.kind, Completing::Mention);
        assert_eq!(completion.hints[0].text, "@src/main.rs");
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.input, "look at @src/main.rs ");
    }

    #[test]
    fn undo_sends_the_checkpoint_and_what_the_user_saw_after_a_second_enter() {
        let mut app = with_checkpoints();
        one_turn(&mut app);
        app.handle_key(ctrl('z'));
        assert_eq!(
            app.handle_key(key(KeyCode::Left)),
            vec![Effect::UndoDiff(nixxa_contracts::CheckpointId::new("c1"))]
        );
        let change = nixxa_contracts::FileChange {
            path: "src/main.rs".into(),
            before: Some(nixxa_contracts::EntryState::Dir { mode: 0o755 }),
            after: None,
            diff: None,
        };
        let diff = nixxa_contracts::WorkspaceDiff { changes: vec![change], not_covered: Vec::new() };
        app.undo_diff(&nixxa_contracts::CheckpointId::new("c1"), Ok(diff));
        assert!(app.handle_key(key(KeyCode::Enter)).is_empty(), "the first enter asks");
        let effects = app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            effects,
            vec![Effect::Send(Command::Undo {
                to: nixxa_contracts::CheckpointId::new("c1"),
                seen: Some(nixxa_contracts::CheckpointId::new("c2")),
            })]
        );
        assert!(app.undo.is_none());
    }

    #[test]
    fn undo_is_refused_during_a_turn_or_an_approval_and_without_checkpoints() {
        let mut app = with_checkpoints();
        one_turn(&mut app);
        app.apply(Event::TurnStarted { turn: turn() });
        assert!(app.handle_key(ctrl('z')).is_empty());
        assert!(app.undo.is_none());
        assert!(app.notice.as_deref().unwrap().contains("between turns"), "{:?}", app.notice);
        // Typed as a message during a turn, it still isn't sent to the agent.
        type_text(&mut app, "/undo");
        assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
        let mut none = App::new(false);
        assert!(none.handle_key(ctrl('z')).is_empty());
        assert!(none.notice.as_deref().unwrap().contains("keeps no checkpoints"));
        let mut early = with_checkpoints();
        assert!(early.handle_key(ctrl('z')).is_empty());
        assert!(early.notice.as_deref().unwrap().contains("nothing to undo yet"));
    }

    #[test]
    fn a_new_checkpoint_or_turn_closes_a_stale_view() {
        let mut app = with_checkpoints();
        one_turn(&mut app);
        app.handle_key(ctrl('z'));
        checkpoint(&mut app, "c3", None);
        assert!(app.undo.is_none(), "what it showed is stale");
        assert!(app.notice.as_deref().unwrap().contains("changed while /undo was open"));
        app.notice = None;
        app.handle_key(ctrl('z'));
        app.apply(Event::TurnStarted { turn: turn() });
        assert!(app.undo.is_none());
    }

    #[test]
    fn restores_and_actions_without_a_checkpoint_show_in_the_transcript() {
        let mut app = with_checkpoints();
        one_turn(&mut app);
        app.apply(Event::NotUndoable {
            turn: turn(),
            before: Some(ActionId::new("a1")),
            reason: "the store is full".into(),
        });
        let undone = nixxa_contracts::WorkspaceDiff::default();
        app.apply(Event::Restored { checkpoint: nixxa_contracts::CheckpointId::new("c1"), undone });
        assert!(matches!(&app.happenings[0].1, Happening::NotUndoable { reason, .. } if reason == "the store is full"));
        let note = &app.conversation.last().unwrap().text;
        assert!(note.starts_with("Undone: the workspace is back as it was at the start of the turn"), "{note}");
    }

    #[test]
    fn a_tab_starts_in_its_start_mode_and_each_session_shown_returns_to_it() {
        let mut app = App::new(true);
        app.start_in(ApprovalMode::Auto);
        assert_eq!(app.mode, ApprovalMode::Auto);
        assert!(app.auto.is_on(), "the approvals see Auto from the start");
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.mode, ApprovalMode::Ask);
        // A resumed session (or the next one) starts as the setting says, not as the last was left.
        app.start_over();
        assert_eq!(app.mode, ApprovalMode::Auto);
        assert!(app.auto.is_on());
        app.start_in(ApprovalMode::Ask);
        app.start_over();
        assert_eq!(app.mode, ApprovalMode::Ask);
        assert!(!app.auto.is_on());
    }

    #[test]
    fn this_directory_starts_in_auto_but_auto_by_hand_still_takes_a_second_press() {
        let mut app = App::new(true);
        app.start_in(ApprovalMode::Auto);
        // The place is chosen after the tab starts (D-163: Auto in every place).
        app.here = true;
        assert_eq!(app.mode, ApprovalMode::Auto);
        assert!(app.auto.is_on());
        app.handle_key(key(KeyCode::BackTab));
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.mode, ApprovalMode::Plan);
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.mode, ApprovalMode::Plan, "the first press only asks");
        assert!(!app.auto.is_on());
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.mode, ApprovalMode::Auto, "the second press confirms");
    }

    #[test]
    fn saving_a_model_closes_the_picker_and_switches_the_account_in_use() {
        use crate::accounts_view::Mode;
        use crate::setup::{ModelPicker, Source};

        let account = AccountRef::new("anthropic", "default");
        let mut app = App::new(true);
        app.account = Some(account.clone());
        let mut view = AccountsView::new(Some(account.clone()));
        let models = vec![ModelInfo { id: "claude-opus-5-5".into(), supports_tools: None, free: None }];
        view.mode = Mode::ChoosingModel(ModelPicker::new(Source::Account(account.clone()), String::new(), models));
        app.accounts = Some(view);
        let effects = app.account_model_saved(Ok((account.clone(), "claude-opus-5-5".into())));
        assert!(matches!(app.accounts.as_ref().unwrap().mode, Mode::List));
        assert!(effects.contains(&Effect::SwitchAccount(account.clone())), "the session switches: {effects:?}");
        assert!(effects.contains(&Effect::ListAccounts));
        // A failure keeps the picker open with the reason, and changes nothing.
        let mut view = AccountsView::new(Some(account.clone()));
        view.mode = Mode::ChoosingModel(ModelPicker::new(Source::Account(account), String::new(), Vec::new()));
        app.accounts = Some(view);
        app.account_model_saved(Err("Anthropic refused it".into()));
        assert!(matches!(
            &app.accounts.as_ref().unwrap().mode,
            Mode::ChoosingModel(picker) if matches!(picker.state, crate::setup::SetupState::Failed(_))
        ));
    }
}

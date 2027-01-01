//! The settings sheet: the same rail and pages FreeHand uses, with Barehand's own controls.
//!
//! The sheet is drawn as a foreground area over the window. All state that does not live in the
//! config (a half-typed key, a scrollable page, the MCP form) is in
//! `SettingsState`, which the app takes out while this page draws.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::mpsc::TryRecvError;

use crate::gui::app::ToastMark;
use crate::gui::background::Worker;
use std::time::{Duration, Instant};

use barehand_core::config::{
    AutoTitles, Density, FontChoice, Language, LeaveMode, McpServerConfig, ProgressUpdates, SideChatContext,
    SideChatEffort, SideChatModel, ThemeMode, TokenEstimation,
};
use barehand_core::models::{
    ApiStyle, ConnectionConfig, InputType, ModelEntry, SERVICES, ServiceAuth, ServiceDef, format_context_window,
};
use barehand_mcp::{format_command_line, format_pairs, is_valid_server_name, parse_command_line, parse_pairs};
use barehand_ui::fonts;
use barehand_ui::motion;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{self, ButtonKind, layout_text, seg_width};
use barehand_ui::widgets::{
    BUTTON_ICON, BUTTON_ICON_GAP, button_at, button_at_enabled, button_font, button_response, button_width,
};
use egui::{
    Align, Color32, Context, CornerRadius, CursorIcon, FontId, Id, Layout, Order, Pos2, Rect, ScrollArea, Sense,
    Stroke, StrokeKind, Ui, UiBuilder, Vec2,
};

use super::shortcuts::{self, KeyBindings, ShortcutAction};
use super::{App, layout_text_tracking, mix, service_mark};
use crate::gui::i18n;
use crate::gui::i18n::t;

use crate::chatgpt;
use crate::connections::{
    delete_api_key, first_available_model, invalid_api_key_message, save_api_key, stored_secret, valid_api_key,
};
use crate::copilot;
use crate::model_discovery::{self, DiscoveryTarget};
use crate::plan_limits::{self, PlanLimit};
use crate::vertex;

#[cfg(feature = "fiatlux")]
#[path = "settings_fiatlux.rs"]
mod local;
#[path = "settings_pages.rs"]
mod pages;

const RAIL_WIDTH: f32 = 248.0;
const NAV_PAD: f32 = 14.0;
const COLUMN_MAX: f32 = 720.0;
const PAGE_PAD: f32 = 64.0;
const TAB_HEIGHT: f32 = 34.89;
/// Inset of the 34 px compact-strip controls in the 60 px strip: the tab select and the close
/// button share one centre line in the narrow and the short-wide layouts.
pub(super) const COMPACT_ROW_INSET: f32 = 13.0;
const TAB_FONT: f32 = 14.0;
const ROW_PAD_X: f32 = 20.0;
const ROW_PAD_Y: f32 = 14.0;
const ROW_TEXT_GAP: f32 = 3.0;
const ROW_GAP: f32 = 20.0;
pub(super) const ROW_MIN: f32 = 64.0;
const CARD_RADIUS: f32 = 16.0;
const CONTROL_HEIGHT: f32 = barehand_ui::theme::CONTROL_HEIGHT;
/// Space between settings categories, measured from the previous block to the title row.
const SECTION_GAP: f32 = 28.0;
/// Space from a category title to its own content.
pub(super) const SECTION_HEAD_GAP: f32 = 14.0;

/// A nested `Ui` can start mid-page. The heading owns its margin, not the enclosing scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SectionLead {
    /// First content below the page title or modal chrome.
    ColumnTop,
    /// The heading follows an earlier card or section in the same flow: it owns the canonical
    /// `SECTION_GAP` above it and nothing else.
    BetweenSections,
}
const FOOTER_GAP: f32 = 14.0;

/// The tabs, in the rail's order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum SettingsTab {
    General,
    Appearance,
    Shortcuts,
    Models,
    Tools,
    Usage,
    Workspaces,
    Trash,
    #[cfg(feature = "fiatlux")]
    Fiatlux,
    About,
}

const ALL_TABS: [SettingsTab; 9 + cfg!(feature = "fiatlux") as usize] = [
    SettingsTab::General,
    SettingsTab::Appearance,
    SettingsTab::Shortcuts,
    SettingsTab::Models,
    SettingsTab::Tools,
    SettingsTab::Usage,
    SettingsTab::Workspaces,
    SettingsTab::Trash,
    #[cfg(feature = "fiatlux")]
    SettingsTab::Fiatlux,
    SettingsTab::About,
];

impl SettingsTab {
    fn title(self, language: Language) -> &'static str {
        match self {
            Self::General => t(language, "General", "通用"),
            Self::Appearance => t(language, "Appearance", "外观"),
            Self::Shortcuts => t(language, "Shortcuts", "快捷键"),
            Self::Models => t(language, "Models", "模型"),
            Self::Tools => t(language, "Tools", "工具"),
            Self::Usage => t(language, "Usage", "用量"),
            Self::Workspaces => t(language, "Workspaces", "工作区"),
            Self::Trash => t(language, "Trash", "回收站"),
            #[cfg(feature = "fiatlux")]
            Self::Fiatlux => fiatlux::NAME,
            Self::About => t(language, "About", "关于"),
        }
    }

    fn lede(self, language: Language) -> &'static str {
        match self {
            Self::General => t(
                language,
                "How conversations and delegated tasks run, and when Barehand asks for your attention.",
                "对话与委派任务如何运行，以及 Barehand 何时提醒你。",
            ),
            Self::Appearance => t(
                language,
                "Theme, language, type and spacing. The theme follows you to every window.",
                "主题、语言、字体与间距。主题会跟随到每个窗口。",
            ),
            Self::Shortcuts => t(
                language,
                "Keys for what you do most. Choose a shortcut and press new keys.",
                "常用操作的按键。选择一个快捷键，再按下新的按键。",
            ),
            Self::Models => t(
                language,
                "The model new conversations use, and how Barehand reaches it. Open conversations keep theirs.",
                "新对话使用的模型，以及 Barehand 如何连接它。已打开的对话保留自己的设置。",
            ),
            Self::Tools => t(
                language,
                "What Barehand reads as instructions, and the servers that add tools.",
                "Barehand 读取的项目说明，以及提供额外工具的服务器。",
            ),
            Self::Usage => t(
                language,
                "Token usage from your conversations, grouped by period and model.",
                "对话的 Token 用量，按时间和模型分组。",
            ),
            Self::Workspaces => t(
                language,
                "Manage conversation folders and the space used by file snapshots.",
                "管理对话的工作文件夹和文件快照占用的空间。",
            ),
            Self::Trash => t(
                language,
                "Deleted conversations, with their history, until you delete them for good.",
                "已删除的对话及其历史，直到你彻底删除。",
            ),
            #[cfg(feature = "fiatlux")]
            Self::Fiatlux => t(
                language,
                "The built-in local reasoning module of Barehand.",
                "Barehand 内置的本地推理模块。",
            ),
            Self::About => "",
        }
    }

    fn group_before(self, language: Language) -> Option<&'static str> {
        match self {
            Self::Usage => Some(t(language, "Data", "数据")),
            #[cfg(feature = "fiatlux")]
            Self::Fiatlux => Some("Barehand"),
            #[cfg(not(feature = "fiatlux"))]
            Self::About => Some("Barehand"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum UsagePeriod {
    Week,
    Month,
    Year,
}

/// A row of a card run. The control itself is drawn by the page.
struct RowSpec<'a> {
    title: &'a str,
    desc: Option<&'a str>,
    control: Vec2,
    /// Height the row adds under its control for its details, reserved in every state so the
    /// rows below stay in place while the panel changes.
    extra_height: f32,
}

fn control_size(width: f32) -> Vec2 {
    Vec2::new(width, CONTROL_HEIGHT)
}

/// The Copilot sign-in width and the extra row height its panel needs. The constants match the
/// panel's drawn offsets exactly (see `draw_copilot_device_code`), so the row reserves its room
/// in every state and the rows below never jump when the panel changes between waiting, code and
/// error.
const COPILOT_CONTROL_WIDTH: f32 = 320.0;
const COPILOT_PANEL_GAP: f32 = 10.0;
const COPILOT_CODE_WIDTH: f32 = 240.0;
const COPILOT_CODE_HEIGHT: f32 = 44.0;
const COPILOT_BUTTON_GAP: f32 = 8.0;
const COPILOT_ERROR_GAP: f32 = 4.0;
const COPILOT_ERROR_LINE: f32 = 1.55 * 13.0;
/// The panel's maximum height: its code, both buttons and the failure line. It is reserved in
/// every state of the sign-in, so the layout is stable even while the code has not arrived yet.
const COPILOT_PANEL_EXTRA: f32 = COPILOT_PANEL_GAP
    + COPILOT_CODE_HEIGHT
    + COPILOT_BUTTON_GAP
    + CONTROL_HEIGHT
    + COPILOT_ERROR_GAP
    + COPILOT_ERROR_LINE;

/// The Models page's three subpages. Only the list and the add/edit form swap with a transition.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ModelsView {
    List,
    PickService,
    Form,
}

impl ModelsView {
    fn of(state: &SettingsState) -> Self {
        if state.connection_form.is_some() {
            Self::Form
        } else if state.pick_service {
            Self::PickService
        } else {
            Self::List
        }
    }

    fn depth(self) -> u8 {
        match self {
            Self::List => 0,
            Self::PickService => 1,
            Self::Form => 2,
        }
    }
}

/// What the Models page's incoming subpage does: going deeper rises from below, going back settles
/// from above. The outgoing snapshot takes the opposite direction.
fn models_enter_sign(previous: Option<ModelsView>, next: ModelsView) -> f32 {
    match previous {
        Some(previous) if next.depth() < previous.depth() => -1.0,
        _ => 1.0,
    }
}

/// A stable key for one Settings tab's page entrance and remembered exit snapshot.
fn settings_tab_key(tab: SettingsTab) -> &'static str {
    match tab {
        SettingsTab::General => "settings-tab-general",
        SettingsTab::Appearance => "settings-tab-appearance",
        SettingsTab::Shortcuts => "settings-tab-shortcuts",
        SettingsTab::Models => "settings-tab-models",
        SettingsTab::Tools => "settings-tab-tools",
        SettingsTab::Usage => "settings-tab-usage",
        SettingsTab::Workspaces => "settings-tab-workspaces",
        SettingsTab::Trash => "settings-tab-trash",
        #[cfg(feature = "fiatlux")]
        SettingsTab::Fiatlux => "settings-tab-fiatlux",
        SettingsTab::About => "settings-tab-about",
    }
}

/// What the incoming tab's page does: a later tab rises from below, an earlier one settles from
/// above, so the page follows the direction the rail's selection plate travels.
fn tab_enter_sign(previous: Option<SettingsTab>, next: SettingsTab) -> f32 {
    let position = |tab: SettingsTab| ALL_TABS.iter().position(|candidate| *candidate == tab).unwrap_or(0);
    match previous {
        Some(previous) if position(next) < position(previous) => -1.0,
        _ => 1.0,
    }
}

/// A form popup that has just closed. `painted_open` marks the frame that painted the form and then
/// closed it; the exit snapshot starts on the following frame.
#[derive(Clone, Copy)]
struct FormClosing {
    started: f64,
    painted_open: bool,
}

/// Advance the input guard that keeps a fading form from passing clicks to the settings page.
fn advance_form_closing(closing: &mut Option<FormClosing>, was_open: bool, is_open: bool, now: f64, animated: bool) {
    if !animated {
        // Reduced motion snaps: there is no ghost to guard against.
        *closing = None;
        return;
    }
    if is_open {
        *closing = None;
        return;
    }
    if was_open {
        *closing = Some(FormClosing {
            started: now,
            painted_open: true,
        });
        return;
    }
    let Some(state) = closing.as_mut() else {
        return;
    };
    if state.painted_open {
        state.painted_open = false;
        state.started = now;
    }
    if now - state.started >= f64::from(motion::ENTER_SECONDS) {
        *closing = None;
    }
}

pub(super) use barehand_ui::widgets::{SegControl, SegMetrics, SegOption};

fn text_segment(label: &str) -> SegOption<'_> {
    SegOption { label, glyph: None }
}

/// A settings page's rectangle and the insets its scrolling content keeps from it.
#[derive(Clone, Copy)]
struct PageFrame {
    rect: Rect,
    pad_x: f32,
    pad_top: f32,
    pad_bottom: f32,
}

struct ConnectionForm {
    id: String,
    service: &'static ServiceDef,
    editing: bool,
}

/// Everything about an open sheet that is not persisted.
pub(super) struct SettingsState {
    tab: SettingsTab,
    connection_form: Option<Arc<ConnectionForm>>,
    /// An unsaved profile whose Auth credential is already in Credential Manager.
    signed_in_unsaved: Option<String>,
    pick_service: bool,
    key_draft: String,
    base_draft: String,
    label_draft: String,
    icon_draft: String,
    color_draft: String,
    /// The user-chosen Provider ID for a new Custom API connection. Existing profiles keep their key.
    provider_id_draft: String,
    /// Whether the Provider ID field has been edited or submitted, so its inline error can show.
    provider_id_touched: bool,
    model_draft: String,
    style_draft: ApiStyle,
    websockets_draft: bool,
    cache_keepalive_s_draft: String,
    cache_keepalive_max_draft: String,
    effort_draft: String,
    extra_draft: String,
    status: Option<String>,
    tool_output_draft: String,
    headless_draft: String,
    request_retries_draft: String,
    stream_retries_draft: String,
    idle_timeout_draft: String,
    retry_budget_draft: String,
    usage_period: UsagePeriod,
    /// The service the Usage page is showing, or empty for all services.
    usage_service: String,
    usage_limits: UsageLimitsUi,
    #[cfg(feature = "fiatlux")]
    local_usage: super::fiatlux_usage::Usage,
    model_discovery: ModelDiscoveryUi,
    saved_models: Vec<ModelEntry>,
    model_editor: Option<ModelEditor>,
    confirm_remove: bool,
    /// The trashed conversation waiting for a typed-ID deletion confirmation.
    trash_confirm: Option<pages::IdConfirmation>,
    /// Only the explicit action in the Trim confirmation starts maintenance.
    workspace_trim: bool,
    /// An unused workspace waiting for a typed-ID removal confirmation.
    workspace_cleanup: Option<pages::IdConfirmation>,
    /// A workspace waiting for a new project folder to copy or move into.
    workspace_promote: Option<String>,
    /// What the person has typed as the new project folder.
    workspace_destination: String,
    /// Why the last copy or move was refused.
    workspace_promote_error: Option<String>,
    /// Focus and scroll to the destination field on the next frame.
    workspace_promote_focus: bool,
    /// A page asked the settings sheet to close (for example Workspaces → Open).
    close_requested: bool,
    mcp_form: Option<McpForm>,
    mcp_sign_ins: McpSignIns,
    mcp_flow: Option<McpOAuthFlow>,
    mcp_error: Option<(String, String)>,
    /// A GitHub Copilot sign-in waiting for the device code or its result.
    copilot: Option<CopilotFlow>,
    /// The last device code the Copilot sign-in showed, kept after the flow ends so the code stays
    /// readable until the sign-in is finished or dismissed.
    copilot_code: Option<copilot::DeviceCode>,
    /// Why the last Copilot sign-in failed, shown beside the button instead of a fading toast.
    copilot_error: Option<String>,
    /// A ChatGPT sign-in waiting for the browser callback or its result.
    chatgpt: Option<SignIn>,
    /// A Google Cloud credential check waiting for its result.
    vertex: Option<SignIn>,
    /// Per-conversation token totals kept between frames while their metadata is unchanged.
    usage_reads: pages::UsageReads,
    /// The Side Chat default prompt's edit overlay, when it is open. It draws over the sheet like
    /// the model and MCP forms; the sheet underneath stays visible and usable again as soon as the
    /// overlay closes.
    side_prompt_editor: Option<SidePromptEditor>,
    /// The last Models subpage drawn, used to choose the transition direction.
    models_view_last: Option<ModelsView>,
    /// Vertical direction of the current Models subpage entrance: +1 from below, -1 from above.
    models_enter_sign: f32,
    /// The last tab page drawn, used to choose the tab page's transition direction.
    tab_last: Option<SettingsTab>,
    /// Vertical direction of the current tab page entrance: +1 from below, -1 from above.
    tab_enter_sign: f32,
    /// A form popup that is fading out; its full-screen guard blocks the settings page until it ends.
    form_closing: Option<FormClosing>,
}

/// The Side Chat default prompt editor's draft and one-shot focus flag.
struct SidePromptEditor {
    text: String,
    focus: bool,
}

#[derive(Default)]
struct McpForm {
    original: Option<String>,
    name: String,
    command: String,
    url: String,
    env: String,
    headers: String,
    error: Option<String>,
}

#[derive(Default)]
struct McpSignIns {
    watch: Option<Worker<BTreeMap<String, String>>>,
    endpoints: Option<BTreeMap<String, String>>,
    failed: bool,
}

impl McpSignIns {
    fn update(&mut self, ctx: &Context) {
        if self.failed {
            return;
        }
        if self.watch.is_none() {
            self.watch = Worker::spawn(ctx, "barehand-mcp-status", |cancel, tx| {
                barehand_mcp::oauth::watch_sign_ins(cancel, |entries| tx.send(entries).is_ok());
            })
            .ok();
        }
        let Some(watch) = &self.watch else {
            self.failed = true;
            return;
        };
        loop {
            match watch.try_recv() {
                Ok(entries) => self.endpoints = Some(entries),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.failed = true;
                    self.endpoints = None;
                    break;
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum McpAuthAction {
    SignIn,
    SignOut,
    Remove,
}

struct McpOAuthFlow {
    server: String,
    url: String,
    action: McpAuthAction,
    worker: Worker<Result<(), String>>,
    notice: Arc<std::sync::Mutex<Option<String>>>,
}

impl McpOAuthFlow {
    fn start(ctx: &Context, server: String, spec: McpServerConfig, action: McpAuthAction) -> std::io::Result<Self> {
        let notice = Arc::new(std::sync::Mutex::new(None));
        let worker_notice = Arc::clone(&notice);
        let worker_ctx = ctx.clone();
        let task_server = server.clone();
        let url = spec.url.clone().unwrap_or_default();
        let worker = Worker::read(ctx, "barehand-mcp-oauth", move |cancel| {
            if action != McpAuthAction::SignIn {
                return barehand_mcp::oauth::forget_for(&task_server, spec.url.as_deref().unwrap_or_default())
                    .map(|_| ())
                    .map_err(|error| error.to_string());
            }
            barehand_mcp::oauth::login_with_options(
                &task_server,
                &spec,
                barehand_mcp::oauth::LoginOptions {
                    open_browser: true,
                    port: 0,
                    timeout: Duration::from_secs(300),
                    header: None,
                    cancel: Some(cancel.clone()),
                },
                &mut |text: &str| {
                    if let Ok(mut slot) = worker_notice.lock() {
                        *slot = Some(text.to_owned());
                    }
                    worker_ctx.request_repaint();
                },
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
        })?;
        Ok(Self {
            server,
            url,
            action,
            worker,
            notice,
        })
    }

    fn notice(&self, language: Language) -> String {
        if self.action != McpAuthAction::SignIn {
            return t(language, "Signing out…", "正在退出登录…").to_owned();
        }
        self.notice
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .unwrap_or_else(|| t(language, "Opening browser to sign in…", "正在打开浏览器登录…").to_owned())
    }
}

fn poll_mcp_flow(app: &mut App, state: &mut SettingsState) {
    let Some(flow) = &state.mcp_flow else { return };
    match flow.worker.try_recv() {
        Err(TryRecvError::Empty) => return,
        Err(TryRecvError::Disconnected) => state.mcp_error = Some((flow.server.clone(), SIGN_IN_STOPPED.into())),
        Ok(Err(message)) => state.mcp_error = Some((flow.server.clone(), message)),
        Ok(Ok(())) => {
            if flow.action == McpAuthAction::Remove
                && app.cfg.mcp_servers.get(&flow.server).and_then(|spec| spec.url.as_ref()) == Some(&flow.url)
            {
                app.cfg.mcp_servers.remove(&flow.server);
                app.save_config();
            }
            state.mcp_sign_ins = McpSignIns::default();
        }
    }
    state.mcp_flow = None;
}

/// How often the Usage page may ask the Codex CLI for the plan again after it failed. A
/// successful answer is reused until "Check again" asks for a fresh one.
const PLAN_LIMIT_RETRY: Duration = Duration::from_secs(60);

#[derive(Default)]
struct UsageLimitsUi {
    worker: Option<Worker<PlanLimit>>,
    result: Option<PlanLimit>,
    /// When the last failure was shown; a failed check is not repeated every frame.
    failed_at: Option<Instant>,
}

impl UsageLimitsUi {
    fn ensure(&mut self, ctx: &Context) {
        if self.worker.is_some() {
            return;
        }
        if let Some(at) = self.failed_at {
            if let Some(wait) = plan_limit_retry_wait(Instant::now(), at) {
                ctx.request_repaint_after(wait);
                return;
            }
            // Retry once due instead of asking for zero-delay repaints forever.
        } else if self.result.is_some() {
            return;
        }
        self.start(ctx, false);
    }

    fn refresh(&mut self, ctx: &Context) {
        if self.worker.is_none() {
            self.start(ctx, true);
        }
    }

    fn start(&mut self, ctx: &Context, fresh: bool) {
        match Worker::read(ctx, "barehand-plan-limits", move |cancel| {
            plan_limits::chatgpt(fresh, cancel)
        }) {
            Ok(worker) => self.worker = Some(worker),
            Err(error) => {
                self.failed_at = Some(Instant::now());
                self.result = Some(plan_limits::unavailable(format!(
                    "The Codex CLI check could not start: {error}"
                )))
            }
        }
    }

    fn poll(&mut self) {
        let Some(worker) = &self.worker else {
            return;
        };
        let result = match worker.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => plan_limits::unavailable("The Codex CLI check stopped unexpectedly."),
        };
        self.failed_at = (result.state != plan_limits::PlanLimitState::Ok).then(Instant::now);
        self.result = Some(result);
        self.worker = None;
    }
}

/// How long a failed plan-limit check should wait before it is started again.
fn plan_limit_retry_wait(now: Instant, failed_at: Instant) -> Option<Duration> {
    PLAN_LIMIT_RETRY
        .checked_sub(now.saturating_duration_since(failed_at))
        .filter(|wait| !wait.is_zero())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiscoveryNoteTone {
    Info,
    Ok,
    Error,
}

#[derive(Default)]
struct ModelDiscoveryUi {
    worker: Option<Worker<Result<Vec<ModelEntry>, String>>>,
    note: Option<(String, DiscoveryNoteTone)>,
    base: String,
    style: ApiStyle,
}

impl ModelDiscoveryUi {
    fn reset(&mut self) {
        self.discard();
        self.base.clear();
        self.style = ApiStyle::Chat;
    }

    fn discard(&mut self) {
        self.worker = None;
        self.note = None;
    }

    fn start(&mut self, ctx: &Context, request: DiscoveryRequest) {
        self.discard();
        self.set_note(DiscoveryNoteTone::Info, "Fetching models…");
        match Worker::read(ctx, "barehand-model-discovery", move |cancel| match request {
            DiscoveryRequest::Endpoint(target) => model_discovery::fetch_models(&target, cancel),
            DiscoveryRequest::Copilot {
                mut target,
                github_token,
            } => {
                let session = copilot::exchange(&barehand_http::WinHttpTransport::default(), cancel, &github_token)?;
                target.api_key = Some(session.token);
                target.base_url = session.api;
                target.extra_headers = copilot::api_headers();
                model_discovery::fetch_models(&target, cancel)
            }
            DiscoveryRequest::ChatGptPlan { connection_id, stored } => {
                model_discovery::fetch_chatgpt_models(&connection_id, Some(&stored), cancel)
            }
        }) {
            Ok(worker) => self.worker = Some(worker),
            Err(error) => self.set_note(
                DiscoveryNoteTone::Error,
                format!("The model fetch could not start: {error}"),
            ),
        }
    }

    fn poll(&mut self) -> Option<Result<Vec<ModelEntry>, String>> {
        let worker = self.worker.as_ref()?;
        let result = match worker.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("The model fetch stopped unexpectedly.".to_owned()),
        };
        self.worker = None;
        Some(result)
    }

    fn sync_target(&mut self, base: &str, style: ApiStyle) {
        let base = normalized_base(base);
        if self.base != base || self.style != style {
            self.discard();
            base.clone_into(&mut self.base);
            self.style = style;
        }
    }

    fn set_note(&mut self, tone: DiscoveryNoteTone, message: impl Into<String>) {
        self.note = Some((message.into(), tone));
    }

    fn note(&self) -> Option<(&str, DiscoveryNoteTone)> {
        self.note.as_ref().map(|(message, tone)| (message.as_str(), *tone))
    }
}

fn normalized_base(base: &str) -> &str {
    base.trim().trim_end_matches('/')
}

const REASONING_EFFORTS: &[&str] = &[
    "none",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];

struct ModelEditor {
    index: Option<usize>,
    original: ModelEntry,
    id: String,
    label: String,
    context_window: String,
    max_output: String,
    input_type: InputType,
    delegate_allowed: bool,
    efforts: String,
    error: Option<String>,
}

impl ModelEditor {
    fn new() -> Self {
        Self {
            index: None,
            original: ModelEntry::default(),
            id: String::new(),
            label: String::new(),
            context_window: String::new(),
            max_output: String::new(),
            input_type: InputType::Text,
            delegate_allowed: true,
            efforts: String::new(),
            error: None,
        }
    }

    fn from_entry(index: usize, entry: &ModelEntry) -> Self {
        Self {
            index: Some(index),
            original: entry.clone(),
            id: entry.id.clone(),
            label: entry.label.clone(),
            context_window: entry.context_window.map(|value| value.to_string()).unwrap_or_default(),
            max_output: entry.max_output.map(|value| value.to_string()).unwrap_or_default(),
            input_type: entry.input_type(),
            delegate_allowed: entry.delegate_allowed,
            efforts: entry.efforts.join(", "),
            error: None,
        }
    }

    fn build(&self, existing: &[ModelEntry]) -> Result<ModelEntry, String> {
        let id = self.id.trim();
        if id.is_empty() {
            return Err("Enter a model id.".to_owned());
        }
        if !model_discovery::valid_model_id(id) {
            return Err("A model id must be 1-1000 characters without control characters.".to_owned());
        }
        if existing
            .iter()
            .enumerate()
            .any(|(index, model)| Some(index) != self.index && model.id == id)
        {
            return Err(format!("A saved model with the id `{id}` already exists."));
        }
        let label: String = self
            .label
            .trim()
            .chars()
            .filter(|character| !character.is_control())
            .take(200)
            .collect();
        let context_window = parse_limit_input(&self.context_window, "Context window")?;
        let Some(context_window) = context_window else {
            return Err("Enter the model's context window.".to_owned());
        };
        let max_output = parse_limit_input(&self.max_output, "Max output")?;
        if let Some(output) = max_output
            && output > context_window
        {
            return Err("Max output cannot exceed the context window.".to_owned());
        }
        let efforts = parse_effort_input(&self.efforts)?;
        let mut entry = self.original.clone();
        entry.id = id.to_owned();
        entry.label = label;
        entry.context_window = Some(context_window);
        entry.max_output = max_output;
        entry.set_input_type(self.input_type);
        entry.delegate_allowed = self.delegate_allowed;
        entry.efforts = efforts;
        Ok(entry)
    }
}

fn parse_limit_input(text: &str, label: &str) -> Result<Option<u32>, String> {
    let cleaned: String = text
        .chars()
        .filter(|character| !matches!(character, ',' | '_' | ' '))
        .collect();
    if cleaned.is_empty() {
        return Ok(None);
    }
    let lower = cleaned.to_ascii_lowercase();
    let (number, multiplier) = if let Some(number) = lower.strip_suffix('k') {
        (number, 1_000.0)
    } else if let Some(number) = lower.strip_suffix('m') {
        (number, 1_000_000.0)
    } else {
        (lower.as_str(), 1.0)
    };
    let value: f64 = number
        .parse()
        .map_err(|_| format!("{label} must be a positive number of tokens."))?;
    if !value.is_finite() || value <= 0.0 {
        return Err(format!("{label} must be a positive number of tokens."));
    }
    let value = (value * multiplier).round();
    if value < 1.0 || value > f64::from(u32::MAX) {
        return Err(format!("{label} must be a positive number of tokens."));
    }
    Ok(Some(value as u32))
}

fn parse_effort_input(text: &str) -> Result<Vec<String>, String> {
    let mut efforts = Vec::new();
    for token in text.split(|character: char| character == ',' || character.is_whitespace()) {
        let token = token.trim().to_ascii_lowercase();
        if token.is_empty() {
            continue;
        }
        if !REASONING_EFFORTS.contains(&token.as_str()) {
            return Err(unknown_effort_error(&token));
        }
        if !efforts.contains(&token) {
            efforts.push(token);
        }
    }
    Ok(efforts)
}

fn shows_cache_keepalive(style: ApiStyle) -> bool {
    style == ApiStyle::Anthropic
}

fn parse_cache_interval(text: &str) -> Result<Option<u64>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let seconds = text
        .parse::<u64>()
        .map_err(|_| "Cache keep-alive must be whole seconds from 0 to 86400.".to_owned())?;
    if seconds > 86_400 {
        return Err("Cache keep-alive must be whole seconds from 0 to 86400.".to_owned());
    }
    Ok(Some(seconds))
}

fn parse_cache_max(text: &str) -> Result<Option<u32>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let count = text
        .parse::<u32>()
        .map_err(|_| "Cache refresh cap must be a whole number from 0 to 200.".to_owned())?;
    if count > 200 {
        return Err("Cache refresh cap must be a whole number from 0 to 200.".to_owned());
    }
    Ok(Some(count))
}

/// One optional reasoning effort for a connection default. Blank means "no override".
fn parse_single_effort(text: &str) -> Result<Option<String>, String> {
    let token = text.trim().to_ascii_lowercase();
    if token.is_empty() {
        return Ok(None);
    }
    if !REASONING_EFFORTS.contains(&token.as_str()) {
        return Err(unknown_effort_error(&token));
    }
    Ok(Some(token))
}

/// One sentence naming every level the effort fields accept, so the list and the message cannot
/// drift apart when a level is added.
fn unknown_effort_error(token: &str) -> String {
    let names = REASONING_EFFORTS.join(", ");
    let names = match names.rsplit_once(", ") {
        Some((head, last)) => format!("{head} or {last}"),
        None => names,
    };
    format!("Unknown reasoning effort `{token}`. Use {names}.")
}

/// Keys a connection may not override, because the dialect builds them from the transcript and
/// the model selection; an override would silently break or redirect the request.
const RESERVED_REQUEST_FIELDS: &[&str] = &[
    "model",
    "messages",
    "input",
    "stream",
    "tools",
    "tool_choice",
    "functions",
    "function_call",
];

/// The extra request fields as compact, sorted JSON for the form.
fn extra_request_text(config: &ConnectionConfig) -> String {
    if config.extra_request.is_empty() {
        return String::new();
    }
    let value = serde_json::Value::Object(config.extra_request.clone().into_iter().collect());
    serde_json::to_string_pretty(&value).unwrap_or_default()
}

/// Parse the extra-request form field: one JSON object of top-level fields to merge into every
/// request body on this connection. Blank means no overrides.
fn parse_extra_request(text: &str) -> Result<BTreeMap<String, serde_json::Value>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(BTreeMap::new());
    }
    if text.len() > 8_192 {
        return Err("Extra request fields are limited to 8192 characters.".to_owned());
    }
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|error| format!("Extra request fields must be one JSON object: {error}."))?;
    let serde_json::Value::Object(object) = value else {
        return Err("Extra request fields must be one JSON object.".to_owned());
    };
    if object.is_empty() {
        return Ok(BTreeMap::new());
    }
    if object.len() > 64 {
        return Err("Extra request fields are limited to 64 keys.".to_owned());
    }
    let mut fields = BTreeMap::new();
    for (name, value) in object {
        let name = name.trim().to_owned();
        if name.is_empty() || name.chars().any(char::is_control) {
            return Err("Extra request field names must be non-empty and printable.".to_owned());
        }
        if RESERVED_REQUEST_FIELDS.contains(&name.as_str()) {
            return Err(format!("`{name}` is set by Barehand itself and cannot be overridden."));
        }
        fields.insert(name, value);
    }
    Ok(fields)
}

/// Messages a Copilot sign-in worker sends back.
enum CopilotMessage {
    /// The device code the person must type.
    Code(copilot::DeviceCode),
    Done(Result<String, String>),
}

/// One running GitHub Copilot sign-in.
struct CopilotFlow {
    worker: Worker<CopilotMessage>,
    connection: String,
}

impl CopilotFlow {
    fn start(ctx: &Context, connection: String) -> Option<Self> {
        let worker = Worker::spawn(ctx, "barehand-copilot-sign-in", |worker_cancel, sender| {
            let transport = barehand_http::WinHttpTransport::default();
            let result = copilot::request_device_code(&transport, worker_cancel).and_then(|code| {
                let _ = sender.send(CopilotMessage::Code(code.clone()));
                let mut wait = code.interval.max(1);
                let deadline = std::time::Instant::now() + Duration::from_secs(code.expires_in.max(1));
                loop {
                    if worker_cancel.is_cancelled() {
                        return Err("the sign-in was cancelled".to_owned());
                    }
                    if std::time::Instant::now() >= deadline {
                        return Err("the device code expired; start the sign-in again".to_owned());
                    }
                    match copilot::poll_access_token(&transport, worker_cancel, &code) {
                        Ok(copilot::Poll::Pending) => {}
                        Ok(copilot::Poll::SlowDown) => wait = wait.saturating_add(5),
                        Ok(copilot::Poll::Expired) => {
                            return Err("the device code expired; start the sign-in again".to_owned());
                        }
                        Ok(copilot::Poll::Denied) => {
                            return Err("the GitHub authorization was declined".to_owned());
                        }
                        Ok(copilot::Poll::Token { token }) => {
                            if worker_cancel.is_cancelled() {
                                return Err("the sign-in was cancelled".to_owned());
                            }
                            copilot::exchange(&transport, worker_cancel, &token)?;
                            return Ok(token);
                        }
                        Err(error) => return Err(error),
                    }
                    if worker_cancel.wait_timeout(
                        Duration::from_secs(wait).min(deadline.saturating_duration_since(std::time::Instant::now())),
                    ) {
                        return Err("the sign-in was cancelled".to_owned());
                    }
                }
            });
            let _ = sender.send(CopilotMessage::Done(result));
        })
        .ok()?;
        Some(Self { worker, connection })
    }

    fn poll(
        &self,
        device: &mut Option<copilot::DeviceCode>,
        mut open: impl FnMut(String),
    ) -> Option<Result<String, String>> {
        loop {
            match self.worker.try_recv() {
                Ok(CopilotMessage::Code(code)) => {
                    open(code.verification_uri.clone());
                    *device = Some(code);
                }
                Ok(CopilotMessage::Done(result)) => return Some(result),
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => return Some(Err(SIGN_IN_STOPPED.into())),
            }
        }
    }
}

const SIGN_IN_STOPPED: &str = "The sign-in stopped unexpectedly.";

/// Workers never write credentials. Dropping a form invalidates even a result already queued.
struct SignIn {
    connection: String,
    worker: Worker<Result<String, String>>,
}

impl SignIn {
    fn chatgpt(ctx: &Context, connection: String) -> Option<Self> {
        let worker = Worker::read(ctx, "barehand-chatgpt-sign-in", |cancel| {
            let listener = chatgpt::bind_callback(chatgpt::CALLBACK_PORT)?;
            let pkce = chatgpt::Pkce::new();
            let state = chatgpt::state();
            barehand_platform::system::open_url(&chatgpt::authorization_url(&pkce, &state))?;
            let code = chatgpt::callback_code(&listener, cancel, &state)?;
            let transport = barehand_http::WinHttpTransport::default();
            chatgpt::exchange_code(&transport, cancel, &code, &pkce.verifier).map(|tokens| tokens.to_json())
        })
        .ok()?;
        Some(Self { connection, worker })
    }

    fn vertex(ctx: &Context, connection: String) -> Option<Self> {
        let worker = Worker::read(ctx, "barehand-vertex-sign-in", |cancel| {
            vertex::acquire(&barehand_http::WinHttpTransport::default(), cancel).map(|token| token.to_json())
        })
        .ok()?;
        Some(Self { connection, worker })
    }

    fn poll(&self) -> Option<Result<String, String>> {
        match self.worker.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(SIGN_IN_STOPPED.into())),
        }
    }
}

fn accept_sign_in(started: &str, active: &str, result: Result<String, String>) -> Result<(), String> {
    if started != active {
        return Err("The active connection changed during sign-in.".into());
    }
    save_api_key(active, &result?)
}

impl SettingsState {
    fn new(app: &App, tab: SettingsTab) -> Self {
        Self {
            tab,
            connection_form: None,
            signed_in_unsaved: None,
            pick_service: tab == SettingsTab::Models && !app.has_provider_model(),
            key_draft: String::new(),
            base_draft: String::new(),
            label_draft: String::new(),
            icon_draft: String::new(),
            color_draft: String::new(),
            provider_id_draft: String::new(),
            provider_id_touched: false,
            model_draft: String::new(),
            style_draft: ApiStyle::Chat,
            websockets_draft: false,
            cache_keepalive_s_draft: String::new(),
            cache_keepalive_max_draft: String::new(),
            effort_draft: String::new(),
            extra_draft: String::new(),
            status: None,
            tool_output_draft: app.cfg.tool_output_suggestion.to_string(),
            headless_draft: app.cfg.headless_max_instances.to_string(),
            request_retries_draft: app.cfg.request_max_retries.to_string(),
            stream_retries_draft: app.cfg.stream_max_retries.to_string(),
            idle_timeout_draft: app.cfg.stream_idle_timeout_ms.to_string(),
            retry_budget_draft: app
                .cfg
                .retry_budget_s
                .map(|seconds| {
                    if seconds.fract() == 0.0 {
                        format!("{seconds:.0}")
                    } else {
                        format!("{seconds}")
                    }
                })
                .unwrap_or_default(),
            usage_period: UsagePeriod::Week,
            usage_service: pages::default_usage_service(app),
            usage_limits: UsageLimitsUi::default(),
            #[cfg(feature = "fiatlux")]
            local_usage: Default::default(),
            model_discovery: ModelDiscoveryUi::default(),
            saved_models: Vec::new(),
            model_editor: None,
            confirm_remove: false,
            trash_confirm: None,
            workspace_trim: false,
            workspace_cleanup: None,
            workspace_promote: None,
            workspace_destination: String::new(),
            workspace_promote_error: None,
            workspace_promote_focus: false,
            close_requested: false,
            mcp_form: None,
            mcp_sign_ins: McpSignIns::default(),
            mcp_flow: None,
            mcp_error: None,
            copilot: None,
            copilot_code: None,
            copilot_error: None,
            chatgpt: None,
            vertex: None,
            usage_reads: pages::UsageReads::default(),
            side_prompt_editor: None,
            models_view_last: None,
            models_enter_sign: 1.0,
            tab_last: None,
            tab_enter_sign: 1.0,
            form_closing: None,
        }
    }

    fn stop_connection_work(&mut self) {
        self.model_discovery.reset();
        self.copilot = None;
        self.copilot_code = None;
        self.copilot_error = None;
        self.chatgpt = None;
        self.vertex = None;
    }

    fn remember_unsaved_sign_in(&mut self, app: &App, connection_id: &str) {
        if !app.connections.iter().any(|connection| connection.id == connection_id) {
            self.signed_in_unsaved = Some(connection_id.to_owned());
        }
    }

    fn is_signed_in(&self, app: &App, id: &str) -> bool {
        self.signed_in_unsaved.as_deref() == Some(id)
            || app
                .connections
                .iter()
                .any(|connection| connection.id == id && connection.api_key.is_some())
    }

    fn sign_out(&mut self, app: &mut App, id: &str, success: &str) {
        self.status = Some(match delete_api_key(id) {
            Ok(()) => {
                self.model_discovery.discard();
                app.refresh_connection(id);
                self.signed_in_unsaved = None;
                success.to_owned()
            }
            Err(error) => error,
        });
    }

    fn begin_workspace_promote(&mut self, id: &str) {
        self.workspace_cleanup = None;
        self.workspace_promote = Some(id.to_owned());
        self.workspace_destination.clear();
        self.workspace_promote_error = None;
        self.workspace_promote_focus = true;
    }

    fn clear_workspace_promote(&mut self) {
        self.workspace_promote = None;
        self.workspace_destination.clear();
        self.workspace_promote_error = None;
        self.workspace_promote_focus = false;
    }
}

/// The next free connection id for a service: the service id itself while it is unused, otherwise
/// `service-2`, `service-3` and so on. Used when a person adds a second profile of one service.
fn next_connection_id(app: &App, service_id: &str) -> String {
    let occupied = |id: &str| {
        app.cfg.connections.contains_key(id)
            || app
                .connections
                .iter()
                .any(|connection| connection.id == id && connection.connected)
    };
    if !occupied(service_id) {
        return service_id.to_owned();
    }
    for index in 2..1_000 {
        let candidate = format!("{service_id}-{index}");
        if !occupied(&candidate) {
            return candidate;
        }
    }
    format!("{service_id}-{}", now_connection_suffix())
}

fn now_connection_suffix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Why a user-chosen Custom API Provider ID cannot be used. `occupied` answers whether another
/// connection already has that key (compared without ASCII case).
fn custom_provider_id_error(candidate: &str, occupied: impl Fn(&str) -> bool) -> Option<String> {
    if candidate.is_empty() {
        return Some("Enter a Provider ID.".to_owned());
    }
    if candidate.trim() != candidate {
        return Some("Provider ID cannot begin or end with whitespace.".to_owned());
    }
    if candidate.contains('/') {
        return Some(
            "Provider ID cannot contain '/'; it separates the provider from the model in a model reference.".to_owned(),
        );
    }
    if candidate.chars().any(char::is_control) {
        return Some("Provider ID cannot contain control characters.".to_owned());
    }
    if candidate.chars().count() > 80 {
        return Some("Provider ID is too long (80 characters at most).".to_owned());
    }
    if SERVICES
        .iter()
        .any(|service| service.id.eq_ignore_ascii_case(candidate))
        // Retired built-in ids still have friendly Usage names, so they must not become a custom
        // connection key either.
        || candidate.eq_ignore_ascii_case("openai")
    {
        return Some("That Provider ID is reserved by a built-in service.".to_owned());
    }
    if occupied(candidate) {
        return Some("Another connection already uses that Provider ID.".to_owned());
    }
    None
}

fn custom_provider_id_occupied(app: &App, candidate: &str) -> bool {
    app.cfg.connections.keys().any(|id| id.eq_ignore_ascii_case(candidate))
        || app
            .connections
            .iter()
            .any(|connection| connection.id.eq_ignore_ascii_case(candidate))
}

/// The key a Custom API save should write: new profiles use the typed Provider ID, while an
/// existing profile keeps its key so editing never has to migrate credentials or conversation refs.
fn save_connection_id(
    service: &ServiceDef,
    editing: bool,
    provider_id_draft: &str,
    connection_id: &str,
    occupied: impl Fn(&str) -> bool,
) -> Result<String, String> {
    if service.id == "custom" && !editing {
        if let Some(error) = custom_provider_id_error(provider_id_draft, occupied) {
            return Err(error);
        }
        return Ok(provider_id_draft.to_owned());
    }
    Ok(connection_id.to_owned())
}

/// The name shown for a connection id: its saved label, else the service name.
fn connection_label(app: &App, connection_id: &str, service_name: &str) -> String {
    if let Some(connection) = app.connections.iter().find(|connection| connection.id == connection_id) {
        return connection.label.clone();
    }
    app.cfg
        .connections
        .get(connection_id)
        .and_then(ConnectionConfig::display_name)
        .unwrap_or(service_name)
        .to_owned()
}

/// Whether a service already has a profile other than this connection.
fn has_sibling_profile(app: &App, service: &ServiceDef, connection_id: &str) -> bool {
    app.cfg
        .connections
        .iter()
        .any(|(id, config)| id != connection_id && config.service_id(id) == service.id)
        || app.connections.iter().any(|connection| {
            connection.id != connection_id
                && connection.service.id == service.id
                && connection.connected
                && !app.cfg.connections.contains_key(&connection.id)
        })
}

/// The label a saved profile effectively carries, including the service/id fallbacks.
fn effective_profile_label(service: &ServiceDef, connection_id: &str, config: &ConnectionConfig) -> String {
    config
        .display_name()
        .unwrap_or(if connection_id == service.id {
            service.name
        } else {
            connection_id
        })
        .to_owned()
}

fn profile_label_taken(app: &App, service: &ServiceDef, connection_id: &str, candidate: &str) -> bool {
    let candidate = candidate.trim();
    if candidate.is_empty() {
        return false;
    }
    app.cfg.connections.iter().any(|(id, config)| {
        id != connection_id
            && config.service_id(id) == service.id
            && effective_profile_label(service, id, config).eq_ignore_ascii_case(candidate)
    }) || app.connections.iter().any(|connection| {
        connection.id != connection_id
            && connection.service.id == service.id
            && connection.connected
            && !app.cfg.connections.contains_key(&connection.id)
            && connection.label.eq_ignore_ascii_case(candidate)
    })
}

/// A distinct starting label for another profile of the same provider, based on its id suffix.
fn suggested_profile_label(app: &App, service: &ServiceDef, connection_id: &str) -> String {
    let start = connection_id
        .strip_prefix(service.id)
        .and_then(|rest| rest.strip_prefix('-'))
        .and_then(|suffix| suffix.parse::<u32>().ok())
        .unwrap_or(2)
        .max(2);
    for index in start..1_000 {
        let candidate = format!("{} {index}", service.name);
        if !profile_label_taken(app, service, connection_id, &candidate) {
            return candidate;
        }
    }
    format!("{} profile", service.name)
}

/// OAuth sign-ins own the endpoint: ChatGPT's request path and Copilot's exchanged endpoint are
/// both supplied by the sign-in, so the address is not a person-editable field.
fn auth_owns_base(service: &ServiceDef) -> bool {
    service.auth == ServiceAuth::OAuth
}

/// When adding an OAuth connection the form shows only sign-in and saved models; editing keeps
/// the meaningful connection defaults.
fn add_form_is_sign_in_only(service: &ServiceDef, editing: bool) -> bool {
    auth_owns_base(service) && !editing
}

/// Start a form for a service, prefilled from the saved connection when there is one.
fn start_form(app: &mut App, state: &mut SettingsState, connection_id: &str, service_id: &str, editing: bool) {
    let saved = app.cfg.connections.get(connection_id);
    let service_id = saved.map_or(service_id, |profile| profile.service_id(connection_id));
    let Some(service) = SERVICES.iter().find(|service| service.id == service_id) else {
        leave_form_to_list(state);
        return;
    };
    // A later catalogue result must not race a draft built from this snapshot.
    app.auth_catalogues.pause_for_edit(connection_id);
    state.tab = SettingsTab::Models;
    state.connection_form = Some(Arc::new(ConnectionForm {
        id: connection_id.to_owned(),
        service,
        editing,
    }));
    state.signed_in_unsaved = (matches!(service.auth, ServiceAuth::OAuth | ServiceAuth::Cloud)
        && !app.connections.iter().any(|connection| connection.id == connection_id)
        && stored_secret(connection_id).is_some())
    .then(|| connection_id.to_owned());
    state.key_draft.clear();
    state.base_draft = saved.and_then(|config| config.api_base.clone()).unwrap_or_default();
    state.label_draft = saved.and_then(|config| config.label.clone()).unwrap_or_default();
    state.icon_draft = saved.and_then(|config| config.icon.clone()).unwrap_or_default();
    state.color_draft = saved.and_then(|config| config.color.clone()).unwrap_or_default();
    state.provider_id_draft = if service_id == "custom" && editing {
        connection_id.to_owned()
    } else {
        String::new()
    };
    state.provider_id_touched = false;
    if !editing && state.label_draft.trim().is_empty() && has_sibling_profile(app, service, connection_id) {
        state.label_draft = suggested_profile_label(app, service, connection_id);
    }
    state.model_draft = saved
        .and_then(|config| config.default_model.clone())
        .unwrap_or_default();
    state.style_draft = service.style(saved);
    state.websockets_draft = saved.is_some_and(|c| c.supports_websockets);
    state.cache_keepalive_s_draft = saved
        .and_then(|config| config.cache_keepalive_s)
        .map(|seconds| seconds.to_string())
        .unwrap_or_default();
    state.cache_keepalive_max_draft = saved
        .and_then(|config| config.cache_keepalive_max)
        .map(|count| count.to_string())
        .unwrap_or_default();
    state.effort_draft = saved
        .and_then(|config| config.default_effort.clone())
        .unwrap_or_default();
    state.extra_draft = saved.map(extra_request_text).unwrap_or_default();
    state.status = None;
    state.confirm_remove = false;
    state.saved_models = saved.map(|config| config.models.clone()).unwrap_or_default();
    state.model_editor = None;
    state.stop_connection_work();
    sync_discovery_target(state, service);
}

fn sync_discovery_target(state: &mut SettingsState, service: &ServiceDef) {
    let base = state.base_draft.trim();
    state.model_discovery.sync_target(
        if base.is_empty() { service.default_base } else { base },
        state.style_draft,
    );
}

fn leave_form_to_list(state: &mut SettingsState) {
    state.key_draft.clear();
    state.connection_form = None;
    state.signed_in_unsaved = None;
    state.pick_service = false;
    state.status = None;
    state.confirm_remove = false;
    state.saved_models.clear();
    state.model_editor = None;
    state.provider_id_draft.clear();
    state.provider_id_touched = false;
    state.stop_connection_work();
}

fn open_state(app: &mut App, ctx: &Context, state: SettingsState) {
    app.storage.invalidate();
    ctx.memory_mut(|memory| memory.surrender_focus(Id::unique("composer-input")));
    app.shortcut_recording = None;
    app.settings = Some(state);
}

pub(super) fn open_default(app: &mut App, ctx: &Context) {
    if app.settings.is_some() {
        return;
    }
    let tab = if app.has_usable_model() {
        SettingsTab::General
    } else {
        SettingsTab::Models
    };
    let state = SettingsState::new(app, tab);
    open_state(app, ctx, state);
}

pub(super) fn open_general(app: &mut App, ctx: &Context) {
    let state = SettingsState::new(app, SettingsTab::General);
    open_state(app, ctx, state);
}

pub(super) fn open_about(app: &mut App, ctx: &Context) {
    let state = SettingsState::new(app, SettingsTab::About);
    open_state(app, ctx, state);
}

pub(super) fn open_shortcuts(app: &mut App, ctx: &Context) {
    app.user_commands.invalidate();
    let state = SettingsState::new(app, SettingsTab::Shortcuts);
    open_state(app, ctx, state);
}

pub(super) fn open_tools(app: &mut App, ctx: &Context) {
    let state = SettingsState::new(app, SettingsTab::Tools);
    open_state(app, ctx, state);
}

pub(super) fn open_models(app: &mut App, ctx: &Context, service: Option<&str>, add_list: bool) {
    let mut state = app
        .settings
        .take()
        .unwrap_or_else(|| SettingsState::new(app, SettingsTab::Models));
    state.tab = SettingsTab::Models;
    if let Some(service_id) = service {
        let editing = app.cfg.connections.contains_key(service_id);
        start_form(app, &mut state, service_id, service_id, editing);
    } else {
        leave_form_to_list(&mut state);
        state.pick_service = add_list;
    }
    open_state(app, ctx, state);
}

fn settings_panel(screen: Rect) -> Rect {
    let margin: f32 = if screen.width() <= 760.0 { 8.0 } else { 24.0 };
    let available = screen.shrink2(Vec2::new(
        margin.min(screen.width() * 0.5),
        margin.min(screen.height() * 0.5),
    ));
    Rect::from_center_size(screen.center(), available.size().min(Vec2::new(1120.0, 800.0)))
}

/// Paint the settings sheet over the window.
pub(super) fn draw(app: &mut App, ctx: &Context, screen: Rect) {
    let Some(mut state) = app.settings.take() else {
        return;
    };
    let palette = app.palette;
    let narrow = screen.width() <= 760.0;
    poll_mcp_flow(app, &mut state);
    let panel = settings_panel(screen);
    if !motion::enabled(ctx) {
        // Reduced motion snaps the form away, so any leftover exit guard must go with it.
        state.form_closing = None;
    }
    let radius = if narrow { 14.0 } else { 20.0 };
    let no_rail = narrow || panel.height() < 640.0;
    let rail_width = if no_rail { 0.0 } else { RAIL_WIDTH };
    let page_rect = Rect::from_min_max(Pos2::new(panel.left() + rail_width, panel.top()), panel.max);
    let page_pad_x = if narrow { 16.0 } else { PAGE_PAD };
    let page_pad_top = if no_rail { 76.0 } else { 60.0 };
    let page_pad_bottom = if narrow { 40.0 } else { 88.0 };
    // The compact tab strip shares the page column's left edge; nothing at the top of the sheet
    // should start left of the heading below it.
    let available = (page_rect.width() - page_pad_x * 2.0).max(0.0);
    let content_w = available.min(COLUMN_MAX);
    let content_left = page_rect.left() + page_pad_x + (available - content_w) * 0.5;

    let recording = app.shortcut_recording.is_some();
    let form_open = form_overlay_open(&state);
    let modal_open = form_open
        || state.form_closing.is_some()
        || state.trash_confirm.is_some()
        || state.workspace_trim
        || state.workspace_cleanup.is_some()
        || (state.workspace_promote.is_some() && !app.storage.workspaces.pending());
    let mut close = false;
    let mut chosen_tab: Option<SettingsTab> = None;
    let entrance = motion::Entrance::swift(Id::unique("settings-enter"));

    egui::Area::new(Id::unique("settings-area"))
        .fade_in(false)
        .order(Order::Foreground)
        .movable(false)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            let _ = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.multiply_opacity(entrance.opacity(ctx));
            let painter = ui.painter().clone();

            // The backdrop dims and blocks the window behind the sheet.
            painter.rect_filled(screen, 0.0, Color32::from_rgba_unmultiplied(8, 9, 12, 142));
            let sheet_mark = motion::mark(ctx, ui.layer_id());
            widgets::elevated_panel(&painter, panel, radius, app.dark, palette.bg);

            if rail_width > 0.0 {
                let nav_rect = Rect::from_min_max(panel.min, Pos2::new(panel.left() + rail_width, panel.bottom()));
                let nav_corners = CornerRadius {
                    nw: radius.round() as u8,
                    ne: 0,
                    sw: radius.round() as u8,
                    se: 0,
                };
                painter.rect_filled(nav_rect, nav_corners, palette.side);
                painter.rect_filled(
                    Rect::from_min_size(
                        Pos2::new(panel.left() + rail_width - 0.5, panel.top()),
                        Vec2::new(1.0, panel.height()),
                    ),
                    0.0,
                    palette.hair,
                );
                if let Some(tab) = draw_nav_rows(ui, panel, state.tab, app.cfg.language, palette) {
                    chosen_tab = Some(tab);
                }
            }

            draw_page(
                app,
                ui,
                &mut state,
                PageFrame {
                    rect: page_rect,
                    pad_x: page_pad_x,
                    pad_top: page_pad_top,
                    pad_bottom: page_pad_bottom,
                },
                palette,
            );
            if state.close_requested {
                close = true;
                state.close_requested = false;
            }

            if no_rail {
                chosen_tab = draw_compact_tab_bar(app, ui, state.tab, panel, content_left, radius);
            }

            // The close button sits above the page and above the compact tab bar. Without the
            // rail it shares the compact strip's centre line with the tab select; with the rail
            // it keeps the rail's own 18 px inset.
            let close_inset = if narrow { 10.0 } else { 18.0 };
            let close_top = if no_rail { COMPACT_ROW_INSET } else { 18.0 };
            let close_rect = Rect::from_min_size(
                Pos2::new(panel.right() - close_inset - 34.0, panel.top() + close_top),
                Vec2::new(34.0, 34.0),
            );
            if draw_close_button(app, ui, close_rect, palette) {
                close = true;
            }

            // The hairline that reads as the outside of the sheet.
            let ring = if app.dark {
                Color32::from_rgba_unmultiplied(255, 255, 255, 23)
            } else {
                Color32::from_rgba_unmultiplied(24, 24, 27, 18)
            };
            painter.rect_stroke(panel, radius, Stroke::new(1.0, ring), StrokeKind::Inside);

            draw_form_overlays(app, &mut state, ctx, panel, palette);
            // The form's exit snapshot is paint-only. Keep an invisible full-sheet guard while it
            // fades so a click can never fall through to the page that was underneath the modal.
            if state.form_closing.is_some() {
                let _ = ui.interact(screen, Id::unique("settings-form-closing-blocker"), Sense::click());
            }
            entrance.dialog(ctx, ui.layer_id(), sheet_mark, panel.center());
        });

    let form_open_after = form_overlay_open(&state);
    let now = ctx.input(|input| input.time);
    advance_form_closing(
        &mut state.form_closing,
        form_open,
        form_open_after,
        now,
        motion::enabled(ctx),
    );

    // Nested dialogs/dropdowns get first refusal; Escape dismisses only the top surface.
    close |= sheet_escape(ctx, recording || modal_open);
    if let Some(tab) = chosen_tab {
        if tab != SettingsTab::Shortcuts {
            app.shortcut_recording = None;
        } else if state.tab != tab {
            app.user_commands.invalidate();
        }
        if tab != SettingsTab::Tools {
            state.mcp_sign_ins = McpSignIns::default();
        }
        if tab != SettingsTab::Trash {
            // A typed-ID confirmation applies to the row it names; another page does not show it,
            // so it is dropped instead of hiding while the person edits a different page.
            state.trash_confirm = None;
        }
        state.tab = tab;
        state.status = None;
    }
    #[cfg(feature = "fiatlux")]
    if state.tab != SettingsTab::Fiatlux {
        state.local_usage = Default::default();
    }
    if state.tab != SettingsTab::Workspaces {
        state.workspace_trim = false;
        app.storage.workspaces.clear();
    }
    if !matches!(state.tab, SettingsTab::Trash | SettingsTab::About) {
        app.storage.trash.clear();
    }
    let layer = egui::LayerId::new(Order::Foreground, Id::unique("settings-area"));
    // The Models subpage's exit snapshot belongs to that tab. Cancel it when the page leaves, so
    // switching tabs or closing the sheet cannot replay a stale Models page over the new surface.
    if (close || state.tab != SettingsTab::Models)
        && let Some(view) = state.models_view_last
    {
        forget_snapshot(ctx, layer, Id::unique(("settings-models-page", models_view_key(view))));
    }
    if close {
        // The whole sheet replays on close; drop the page's own exit snapshot so it does not
        // paint a second, translucent copy of the page over the sheet's ghost.
        forget_snapshot(
            ctx,
            layer,
            Id::unique(("settings-tab-page", settings_tab_key(state.tab))),
        );
        app.storage.invalidate();
        app.shortcut_recording = None;
        app.settings = None;
        app.focus_composer = true;
    } else {
        app.settings = Some(state);
    }
}

fn sheet_escape(ctx: &Context, blocked: bool) -> bool {
    !blocked && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
}

/// Window-level form dialogs. They are intentionally drawn after the
/// scrolled page, not inside it: a modal gets a fixed footer, a centered panel and an internal
/// scroll body, while the page underneath keeps every one of its own actions.
fn form_width(available: f32, preferred: f32) -> f32 {
    (available - 24.0).max(0.0).min(preferred)
}

fn form_overlay_open(state: &SettingsState) -> bool {
    state.model_editor.is_some() || state.mcp_form.is_some() || state.side_prompt_editor.is_some()
}

fn draw_form_overlays(app: &mut App, state: &mut SettingsState, ctx: &Context, area: Rect, palette: Palette) {
    let body_max = (area.height() - 230.0).max(150.0);
    if state.model_editor.is_some() {
        let Some(service) = state.connection_form.as_ref().map(|form| form.service) else {
            state.model_editor = None;
            return;
        };
        let panel_w = form_width(area.width(), 760.0);
        let (cancelled, close) = pages::form_popup(
            ctx,
            "settings-model-editor",
            pages::PopupFrame {
                area,
                width: panel_w,
                body_max_height: body_max,
            },
            palette,
            app.dark,
            |ui, max_body| draw_model_editor(app, ui, state, service, ui.available_width(), max_body, palette),
        );
        if close || cancelled {
            state.model_editor = None;
        }
        return;
    }
    if state.mcp_form.is_some() {
        let panel_w = form_width(area.width(), 860.0);
        let (cancelled, close) = pages::form_popup(
            ctx,
            "settings-mcp-form",
            pages::PopupFrame {
                area,
                width: panel_w,
                body_max_height: body_max,
            },
            palette,
            app.dark,
            |ui, max_body| draw_mcp_form(app, ui, state, ui.available_width(), max_body, palette),
        );
        if close || cancelled {
            state.mcp_form = None;
        }
        return;
    }
    if state.side_prompt_editor.is_some() {
        draw_side_prompt_editor(app, ctx, state, area);
    }
}

/// Paint the Settings rail rows and return the clicked tab. Takes the row inputs rather than an
/// `App` so tests can drive the row geometry and label crossfade directly.
fn draw_nav_rows(
    ui: &Ui,
    panel: Rect,
    current: SettingsTab,
    language: Language,
    palette: Palette,
) -> Option<SettingsTab> {
    let ctx = ui.ctx().clone();
    let painter = ui.painter().clone();
    let text_x = panel.left() + NAV_PAD + 12.0;
    let row_x = panel.left() + NAV_PAD;
    let row_w = RAIL_WIDTH - NAV_PAD * 2.0;
    let mut y = panel.top() + 22.0;
    let caption_line = 12.5 * 1.55;
    let caption = layout_text(
        &ctx,
        t(language, "Settings", "设置"),
        FontId::new(12.5, fonts::named(fonts::SEMIBOLD)),
        palette.muted,
        row_w,
        Some(caption_line),
    );
    painter.galley(Pos2::new(text_x, y + 2.0), caption, Color32::PLACEHOLDER);
    y += 2.0 + caption_line + 12.0;

    let selection_shape = painter.add(egui::Shape::Noop);
    let mut clicked = None;
    let mut first_child = false;
    for tab in ALL_TABS {
        if let Some(group) = tab.group_before(language) {
            if !first_child {
                y += 2.0;
            }
            first_child = false;
            y += 22.0;
            // A group heading reads as a heading, not as another tab: the menu's size and ink.
            let heading = layout_text(
                &ctx,
                group,
                FontId::new(11.5, fonts::named(fonts::SEMIBOLD)),
                palette.faint,
                row_w - 24.0,
                Some(11.5 * super::BODY_LINE),
            );
            painter.galley(Pos2::new(text_x, y), heading, Color32::PLACEHOLDER);
            y += 11.5 * super::BODY_LINE + 6.0;
        }
        if !first_child {
            y += 2.0;
        }
        first_child = false;
        let row = Rect::from_min_size(Pos2::new(row_x, y), Vec2::new(row_w, TAB_HEIGHT));
        let response = ui
            .interact(row, Id::unique(("settings-tab", tab.title(language))), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        let selected = current == tab;
        if selected {
            let plate = motion::selection_rect(&ctx, Id::unique("settings-nav-plate"), row);
            painter.set(
                selection_shape,
                egui::epaint::RectShape::filled(
                    plate,
                    barehand_ui::theme::control_radius(row.height()),
                    palette.fill_strong,
                ),
            );
        } else {
            let hover = motion::row_hover(
                &ctx,
                response.id.with("hover"),
                response.hovered() || response.has_focus(),
            );
            painter.rect_filled(
                row,
                barehand_ui::theme::control_radius(row.height()),
                palette.hover.gamma_multiply(hover),
            );
        }
        // The label moves with the plate: weight and ink cross-fade on the control clock. Both
        // faces share the label band, so the text never shifts while it changes face.
        let selected_t = motion::toggle(&ctx, response.id.with("selected"), selected);
        let hover_t = motion::hover(
            &ctx,
            response.id.with("hover-tint"),
            response.hovered() || response.has_focus(),
        );
        let color = palette.soft.lerp_to_gamma(palette.ink, selected_t.max(hover_t));
        widgets::paint_weighted_label(
            &painter,
            row.shrink2(Vec2::new(12.0, 0.0)),
            tab.title(language),
            TAB_FONT,
            Align::Min,
            color,
            selected_t,
        );
        if response.clicked() {
            clicked = Some(tab);
        }
        y += TAB_HEIGHT;
    }
    clicked
}

fn draw_close_button(app: &mut App, ui: &Ui, rect: Rect, palette: Palette) -> bool {
    let ctx = ui.ctx().clone();
    let painter = ui.painter().clone();
    let response = ui
        .interact(rect, Id::unique("settings-close"), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    let color = widgets::paint_button(ui, rect, &response, widgets::ButtonKind::Quiet, palette);
    app.icons.paint(
        &ctx,
        &painter,
        "close",
        Rect::from_center_size(rect.center(), Vec2::new(18.0, 18.0)),
        color,
    );
    response.clicked()
}

fn draw_compact_tab_bar(
    app: &App,
    ui: &mut Ui,
    tab: SettingsTab,
    panel: Rect,
    content_left: f32,
    radius: f32,
) -> Option<SettingsTab> {
    let palette = app.palette;
    let painter = ui.painter().clone();
    let height = 60.0;
    let strip = Rect::from_min_size(panel.min, Vec2::new(panel.width(), height));
    let corners = CornerRadius {
        nw: radius.round() as u8,
        ne: radius.round() as u8,
        sw: 0,
        se: 0,
    };
    painter.rect_filled(strip, corners, palette.bg);
    painter.rect_filled(
        Rect::from_min_size(
            Pos2::new(panel.left(), panel.top() + height - 1.0),
            Vec2::new(panel.width(), 1.0),
        ),
        0.0,
        palette.hair,
    );
    let _ = ui.interact(strip, Id::unique("settings-compact-bar"), Sense::click());

    // The page column already includes its 16 px narrow or 64 px wide inset.
    let left = content_left;
    let width = (panel.right() - 54.0 - left).clamp(0.0, 200.0);
    let rect = Rect::from_min_size(Pos2::new(left, panel.top() + COMPACT_ROW_INSET), Vec2::new(width, 34.0));

    let titles = ALL_TABS.map(|tab| tab.title(app.cfg.language));
    crate::gui::dropdown::select(
        ui,
        rect,
        "settings-compact-tab",
        tab.title(app.cfg.language),
        &titles,
        app.palette,
        crate::gui::dropdown::SelectStyle::Navigation((panel.bottom() - rect.bottom() - 12.0).max(160.0)),
    )
    .and_then(|index| ALL_TABS.get(index).copied())
}

fn draw_page(app: &mut App, ui: &mut Ui, state: &mut SettingsState, frame: PageFrame, palette: Palette) {
    let PageFrame {
        rect: page_rect,
        pad_x,
        pad_top,
        pad_bottom,
    } = frame;
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(page_rect)
            .layout(Layout::top_down(Align::Min)),
        |ui| {
            ui.set_clip_rect(page_rect.intersect(ui.clip_rect()));
            let id = (
                "settings-page",
                state.tab.title(app.cfg.language),
                state
                    .connection_form
                    .as_ref()
                    .map(|form| (form.id.as_str(), form.editing)),
                state.pick_service,
                state.usage_period,
            );
            ui.spacing_mut().scroll.bar_width = 8.0;
            ScrollArea::vertical()
                .id_salt(id)
                .auto_shrink([false, false])
                .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                .show(ui, |ui| {
                    // The reference layout has explicit margins; let no implicit egui spacing shift
                    // its heading and section rhythm.
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let viewport = ui.available_width();
                    let available = (viewport - pad_x * 2.0).max(0.0);
                    let content_w = available.min(COLUMN_MAX);
                    let left = pad_x + (available - content_w) * 0.5;
                    ui.add_space(pad_top);
                    let gap_x = ui.spacing().item_spacing.x;
                    ui.scope(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.horizontal(|ui| {
                            ui.add_space(left);
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.x = gap_x;
                                ui.spacing_mut().item_spacing.y = 0.0;
                                ui.set_width(content_w);
                                // The rail's plate slides to the new tab, so the page crossfades
                                // with it: the outgoing page's last full frame fades and lifts
                                // while the incoming page fades and rises into place.
                                let layer = ui.layer_id();
                                let tab_key = settings_tab_key(state.tab);
                                if state.tab_last != Some(state.tab) {
                                    state.tab_enter_sign = tab_enter_sign(state.tab_last, state.tab);
                                    state.tab_last = Some(state.tab);
                                }
                                let start = motion::mark(ui.ctx(), layer);
                                let entrance = motion::Entrance::swift(Id::unique(("settings-tab-enter", tab_key)));
                                let opacity = entrance.opacity(ui.ctx());
                                ui.scope(|ui| {
                                    ui.multiply_opacity(opacity);
                                    page_head(ui, state.tab, content_w, app.cfg.language, palette);
                                    draw_tab(app, ui, state, content_w, palette);
                                });
                                let end = motion::mark(ui.ctx(), layer);
                                // Keep the snapshot current only once the page has settled, so an
                                // exit ghost always replays a complete frame rather than one caught
                                // mid-entrance.
                                if opacity >= 1.0 {
                                    motion::remember_slide(
                                        ui.ctx(),
                                        Id::unique(("settings-tab-page", tab_key)),
                                        layer,
                                        start..end,
                                        Vec2::new(0.0, -motion::RISE_FROM),
                                        motion::SLIDE_SECONDS,
                                    );
                                }
                                entrance.settle(
                                    ui.ctx(),
                                    layer,
                                    start,
                                    Vec2::new(0.0, state.tab_enter_sign * motion::RISE_FROM),
                                );
                            });
                        });
                    });
                    ui.add_space(pad_bottom);
                });
        },
    );
}

fn page_head(ui: &mut Ui, tab: SettingsTab, width: f32, language: Language, palette: Palette) {
    let ctx = ui.ctx().clone();
    let title = layout_text_tracking(
        &ctx,
        tab.title(language),
        FontId::new(28.0, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        width,
        Some(33.6),
        -0.616,
    );
    let title_h = title.size().y;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, title_h), Sense::hover());
    ui.painter().galley(rect.min, title, Color32::PLACEHOLDER);
    if !tab.lede(language).is_empty() {
        ui.add_space(10.0);
        let lede = layout_text(
            &ctx,
            tab.lede(language),
            FontId::new(14.5, fonts::regular()),
            palette.muted,
            width,
            Some(14.5 * 1.55),
        );
        let lede_h = lede.size().y;
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, lede_h), Sense::hover());
        ui.painter().galley(rect.min, lede, Color32::PLACEHOLDER);
    }
    ui.add_space(SECTION_GAP);
}

fn draw_tab(app: &mut App, ui: &mut Ui, state: &mut SettingsState, width: f32, palette: Palette) {
    match state.tab {
        SettingsTab::General => draw_general_page(app, ui, state, width, palette),
        SettingsTab::Appearance => draw_appearance_page(app, ui, width, palette),
        SettingsTab::Models => draw_models_page(app, ui, state, width, palette),
        SettingsTab::Shortcuts => draw_shortcuts_page(app, ui, width, palette),
        SettingsTab::Tools => draw_tools_page(app, ui, state, width, palette),
        SettingsTab::Usage => pages::draw_usage_page(app, ui, state, width, palette),
        SettingsTab::Workspaces => pages::draw_workspaces_page(app, ui, state, width, palette),
        SettingsTab::Trash => pages::draw_trash_page(app, ui, state, width, palette),
        #[cfg(feature = "fiatlux")]
        SettingsTab::Fiatlux => local::draw(app, ui, &mut state.local_usage, width, palette),
        SettingsTab::About => pages::draw_about_page(app, ui, width, palette),
    }
}

// ---- shared drawing helpers -------------------------------------------------------------------

fn set_card(palette: Palette) -> Color32 {
    mix(palette.bg, palette.ink, 0.016)
}

fn row_text_width(width: f32, control_width: f32) -> f32 {
    if row_stacked(width, control_width) {
        (width - ROW_PAD_X * 2.0).max(0.0)
    } else {
        row_text_width_side_by_side(width, control_width)
    }
}

/// A two-column row needs room for its copy as well as its control. When the copy would be
/// squeezed below this width, the control moves under the text instead of overlapping it.
fn row_stacked(width: f32, control_width: f32) -> bool {
    control_width > 0.0 && row_text_width_side_by_side(width, control_width) < 200.0
}

fn row_text_width_side_by_side(width: f32, control_width: f32) -> f32 {
    (width - ROW_PAD_X * 2.0 - control_width - ROW_GAP).max(0.0)
}

/// Measure and paint the very same wrapped text, including the active palette.
struct RowLayout {
    title: Arc<egui::Galley>,
    desc: Option<Arc<egui::Galley>>,
    text_height: f32,
    height: f32,
}

fn measure_row(ui: &Ui, width: f32, spec: &RowSpec, palette: Palette) -> RowLayout {
    let text_w = row_text_width(width, spec.control.x);
    let title = layout_text(
        ui.ctx(),
        spec.title,
        FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        text_w,
        Some(19.6),
    );
    let desc = spec.desc.map(|desc| {
        layout_text(
            ui.ctx(),
            desc,
            FontId::new(13.0, fonts::regular()),
            palette.muted,
            text_w,
            Some(19.5),
        )
    });
    row_layout(width, spec, title, desc)
}

fn row_layout(width: f32, spec: &RowSpec, title: Arc<egui::Galley>, desc: Option<Arc<egui::Galley>>) -> RowLayout {
    let text_height = title.size().y + desc.as_ref().map_or(0.0, |desc| ROW_TEXT_GAP + desc.size().y);
    let height = if row_stacked(width, spec.control.x) {
        (text_height + 10.0 + spec.control.y + ROW_PAD_Y * 2.0 + spec.extra_height).max(ROW_MIN)
    } else {
        // The extra height is reserved beneath the control, outside the row's own
        // content block, so the text and the control keep sharing the block's centre line.
        text_height.max(spec.control.y) + ROW_PAD_Y * 2.0 + spec.extra_height
    };
    RowLayout {
        title,
        desc,
        text_height,
        height,
    }
}

/// Paint one card and its labels. Return the control slots in the same order as the specs.
fn draw_rows<const N: usize>(ui: &mut Ui, width: f32, specs: &[RowSpec; N], palette: Palette) -> [Rect; N] {
    let layouts = specs.each_ref().map(|spec| measure_row(ui, width, spec, palette));
    let mut slots = [Rect::NOTHING; N];
    paint_rows(ui, width, specs, layouts, palette, &mut slots);
    slots
}

fn dynamic_rows(ui: &mut Ui, width: f32, specs: &[RowSpec], palette: Palette) -> Vec<Rect> {
    draw_measured_rows(ui, width, specs, palette, measure_row)
}

fn draw_measured_rows(
    ui: &mut Ui,
    width: f32,
    specs: &[RowSpec],
    palette: Palette,
    measure: impl Fn(&Ui, f32, &RowSpec, Palette) -> RowLayout,
) -> Vec<Rect> {
    let layouts: Vec<_> = specs.iter().map(|spec| measure(ui, width, spec, palette)).collect();
    let mut slots = vec![Rect::NOTHING; specs.len()];
    paint_rows(ui, width, specs, layouts, palette, &mut slots);
    slots
}

fn paint_rows(
    ui: &mut Ui,
    width: f32,
    specs: &[RowSpec],
    layouts: impl AsRef<[RowLayout]> + IntoIterator<Item = RowLayout>,
    palette: Palette,
    slots: &mut [Rect],
) {
    let heights = layouts.as_ref().iter().map(|layout| layout.height);
    let mut pos = allocate_card(ui, width, heights, palette);
    for ((slot, spec), layout) in slots.iter_mut().zip(specs).zip(layouts) {
        let row = next_row(&mut pos, width, layout.height);
        draw_row_text(ui, row, spec, layout);
        *slot = text_area_rect(row, spec.control.x, spec.control.y, spec.extra_height);
    }
}

fn allocate_run<Heights: ExactSizeIterator<Item = f32> + Clone>(
    ui: &mut Ui,
    width: f32,
    heights: Heights,
    palette: Palette,
) -> impl ExactSizeIterator<Item = Rect> + use<Heights> {
    let mut pos = allocate_card(ui, width, heights.clone(), palette);
    heights.map(move |height| next_row(&mut pos, width, height))
}

fn allocate_card(
    ui: &mut Ui,
    width: f32,
    heights: impl ExactSizeIterator<Item = f32> + Clone,
    palette: Palette,
) -> Pos2 {
    if heights.len() == 0 {
        return ui.cursor().min;
    }
    let total: f32 = heights.clone().sum();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, total), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CARD_RADIUS, set_card(palette));
    painter.rect_stroke(rect, CARD_RADIUS, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
    let mut y = rect.top();
    let separators = heights.len() - 1;
    for height in heights.take(separators) {
        y += height;
        painter.rect_filled(
            Rect::from_min_size(Pos2::new(rect.left(), y - 0.5), Vec2::new(width, 1.0)),
            0.0,
            palette.hair,
        );
    }
    rect.min
}

fn next_row(pos: &mut Pos2, width: f32, height: f32) -> Rect {
    let rect = Rect::from_min_size(*pos, Vec2::new(width, height));
    pos.y = rect.bottom();
    rect
}

const FORM_FOOTER_GAP: f32 = 14.0;
const FORM_FOOTER_PAD: f32 = 18.0;

/// A wrapped header and the footer own their measured space even on a short viewport. Only
/// the middle scrolls, so validation errors cannot move Save below the bottom of the window.
fn form_scroll(ui: &Ui, max_height: f32) -> ScrollArea {
    let remaining = ui.available_height() - CONTROL_HEIGHT - FORM_FOOTER_GAP - ui.spacing().item_spacing.y;
    ScrollArea::vertical()
        .max_height(remaining.max(0.0).min(max_height))
        .min_scrolled_height(0.0)
        .auto_shrink([false, true])
        .scroll_bar_visibility(widgets::scroll_bar_visibility(ui.ctx()))
}

/// Preserve the left/right alignment while there is room. Once both actions would collide,
/// fit them together instead of letting the destructive target overlap the primary one.
fn footer_actions(row: Rect, left: f32, right: f32) -> [Rect; 2] {
    if left + right + 8.0 > row.width() && left > 0.0 {
        return widgets::fitted_columns(row, &[left, right], 8.0);
    }
    [
        Rect::from_min_size(row.min, Vec2::new(left, row.height())),
        Rect::from_min_max(Pos2::new((row.right() - right).max(row.left()), row.top()), row.max),
    ]
}

fn connection_actions(row: Rect, remove: f32, make_default: f32, save: f32) -> [Rect; 3] {
    let [remove_rect, save_rect] = footer_actions(row, remove, save);
    let left = remove_rect.right() + if remove > 0.0 { 8.0 } else { 0.0 };
    let make_rect = if make_default == 0.0 || left + make_default + 8.0 <= save_rect.left() {
        Rect::from_min_size(Pos2::new(left, row.top()), Vec2::new(make_default, row.height()))
    } else {
        let next = row.translate(Vec2::new(0.0, row.height() + 8.0));
        footer_actions(next, 0.0, make_default)[1]
    };
    [remove_rect, make_rect, save_rect]
}

fn prompt_actions(row: Rect) -> [Rect; 3] {
    let [reset, pair] = footer_actions(row, 112.0, 82.0 * 2.0 + 8.0);
    let [cancel, accept] = widgets::fitted_columns(pair, &[1.0; 2], 8.0);
    [reset, cancel, accept]
}

fn draw_row_text(ui: &Ui, row: Rect, spec: &RowSpec, layout: RowLayout) {
    let axis = if row_stacked(row.width(), spec.control.x) {
        row.top() + ROW_PAD_Y + layout.text_height * 0.5
    } else {
        row_axis_y(row, spec.extra_height)
    };
    let x = row.left() + ROW_PAD_X;
    let mut top = axis - layout.text_height * 0.5;
    for galley in std::iter::once(layout.title).chain(layout.desc) {
        let height = galley.size().y;
        widgets::paint_galley_text_band_centered(ui.painter(), x, top + height * 0.5, galley);
        top += height + ROW_TEXT_GAP;
    }
}

/// The horizontal centre a row's text and control share. A row that reserves height under its
/// control for details keeps them outside the block the axis is centred in, so the
/// control never drifts away from its label when the panel is tall.
fn row_axis_y(row: Rect, extra_height: f32) -> f32 {
    row.top() + (row.height() - extra_height).max(0.0) * 0.5
}

fn section_head(
    app: &mut App,
    ui: &mut Ui,
    width: f32,
    title: &str,
    action: Option<(&str, Option<&str>, Id)>,
    lead: SectionLead,
    palette: Palette,
) -> bool {
    section_head_actions(app, ui, width, title, action.as_slice(), lead, palette).is_some()
}

fn section_top_space(lead: SectionLead) -> f32 {
    match lead {
        SectionLead::ColumnTop => 0.0,
        SectionLead::BetweenSections => SECTION_GAP,
    }
}

fn section_head_actions(
    app: &mut App,
    ui: &mut Ui,
    width: f32,
    title: &str,
    actions: &[(&str, Option<&str>, Id)],
    lead: SectionLead,
    palette: Palette,
) -> Option<usize> {
    ui.add_space(section_top_space(lead));
    let widths: Vec<f32> = actions
        .iter()
        .map(|(label, icon, _)| button_width(ui, label, *icon))
        .collect();
    let action_w = section_actions_width(&widths);
    let stacked = !actions.is_empty() && width < action_w + 160.0;
    let title_w = if stacked || actions.is_empty() {
        width
    } else {
        (width - action_w - 16.0).max(0.0)
    };
    let heading = layout_text(
        ui.ctx(),
        title,
        FontId::new(15.0, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        title_w,
        Some(23.25),
    );
    // Keep the same title axis when actions wrap below a category instead of beside it.
    let title_h = heading.size().y.max(CONTROL_HEIGHT);
    let row_height = title_h + if stacked { 12.0 + CONTROL_HEIGHT } else { 0.0 };
    let (row, _) = ui.allocate_exact_size(Vec2::new(width, row_height), Sense::hover());
    let heading_rect = Rect::from_min_size(row.min, Vec2::new(title_w, title_h));
    widgets::paint_galley_text_band_centered(
        &ui.painter().with_clip_rect(heading_rect.intersect(ui.clip_rect())),
        row.left(),
        heading_rect.center().y,
        heading,
    );
    let mut clicked = None;
    for (index, (&action, btn)) in actions
        .iter()
        .zip(section_action_rects(row, &widths, stacked))
        .enumerate()
    {
        if action_button_at(app, ui, btn, action, ButtonKind::Quiet, palette) {
            clicked = Some(index);
        }
    }
    ui.add_space(SECTION_HEAD_GAP);
    clicked
}

fn section_actions_width(widths: &[f32]) -> f32 {
    widths.iter().sum::<f32>() + 8.0 * widths.len().saturating_sub(1) as f32
}

fn section_action_pair(row: Rect, widths: &[f32; 2]) -> [Rect; 2] {
    let mut slots = section_action_rects(row, widths, false);
    std::array::from_fn(|_| slots.next().unwrap())
}

fn section_action_rects(row: Rect, widths: &[f32], stacked: bool) -> impl Iterator<Item = Rect> + '_ {
    let width = section_actions_width(widths).min(row.width());
    let top = if stacked {
        row.bottom() - CONTROL_HEIGHT
    } else {
        row.center().y - CONTROL_HEIGHT * 0.5
    };
    widgets::column_rects(
        Rect::from_min_size(Pos2::new(row.right() - width, top), Vec2::new(width, CONTROL_HEIGHT)),
        widths,
        8.0,
    )
}

/// Section actions may include a glyph. Plain labels use the shared text-button renderer.
fn action_button_at(
    app: &mut App,
    ui: &Ui,
    rect: Rect,
    (label, icon, id): (&str, Option<&str>, Id),
    kind: ButtonKind,
    palette: Palette,
) -> bool {
    let Some(icon) = icon else {
        return button_at(ui, rect, label, kind, id, palette);
    };
    let response = ui
        .interact(rect, id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    let fg = widgets::paint_button(ui, rect, &response, kind, palette);
    widgets::paint_action_content(
        ui,
        rect,
        label,
        button_font(),
        fg,
        BUTTON_ICON + BUTTON_ICON_GAP,
        |painter, left| {
            let center = left + Vec2::new(BUTTON_ICON * 0.5, 0.0);
            app.icons.paint(
                ui.ctx(),
                painter,
                icon,
                Rect::from_center_size(center, Vec2::splat(BUTTON_ICON)),
                fg,
            );
        },
    );
    response.clicked()
}

/// A 30 x 30 caption-style icon button: rounded hover plate, brighter icon and tooltip.
fn toggle_at(ui: &Ui, rect: Rect, on: bool, id: Id, palette: Palette) -> bool {
    // One shared progress drives both track colour and knob position so the knob never arrives
    // before or after its track changes state; a switch answers on the control clock like every
    // other hover/press/switch in the app. 40x24 track with a 20px knob at 2px inset travels from
    // centre-8 to centre+8 (2px on the left, 2px on the right, matching FreeHand `.switch`).
    let progress = motion::toggle(ui.ctx(), id.with("position"), on);
    let track = Rect::from_center_size(rect.center(), Vec2::new(40.0, 24.0));
    // The track is the whole control: the 34 px row slot has no painted surface above or below
    // it, so the hit target is the painted switch and nothing else.
    let response = ui
        .interact(track, id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    let painter = ui.painter();
    painter.rect_filled(
        track,
        track.height() * 0.5,
        palette.fill_strong.lerp_to_gamma(palette.accent, progress),
    );
    let knob = track.center() + Vec2::new(-8.0 + 16.0 * progress, 0.0);
    painter.circle_filled(knob, 10.0, Color32::WHITE);
    barehand_ui::widgets::focus_ring(
        ui,
        id.with("focus"),
        track.expand(2.0),
        track.height() * 0.5 + 2.0,
        response.has_focus(),
        palette,
    );
    response.clicked()
}

fn seg_at(app: &mut App, ui: &Ui, rect: Rect, control: SegControl, palette: Palette) -> Option<usize> {
    widgets::paint_segmented(
        ui,
        rect,
        control,
        palette,
        Some(&mut app.icons),
        widgets::SegFit::Natural,
    )
}

fn select_at(
    ui: &mut Ui,
    rect: Rect,
    id: &'static str,
    selected: &str,
    options: &[impl AsRef<str>],
    palette: Palette,
) -> Option<usize> {
    crate::gui::dropdown::select(
        ui,
        rect,
        id,
        selected,
        options,
        palette,
        crate::gui::dropdown::SelectStyle::Form,
    )
}

fn text_input_at(
    ui: &mut Ui,
    rect: Rect,
    id: Id,
    value: &mut String,
    hint: &str,
    password: bool,
    palette: Palette,
) -> egui::Response {
    ui.put(
        rect,
        egui::TextEdit::singleline(value)
            .id(id)
            .font(FontId::new(14.0, fonts::regular()))
            .text_color(palette.ink)
            .hint_text(hint.to_owned())
            .password(password)
            .desired_width(rect.width().max(20.0)),
    )
}

/// A read-only field in the same surface as [`text_input_at`], used for an existing Provider ID
/// so editing a profile can never strand its credential or conversation references.
fn read_only_text_at(ui: &mut Ui, rect: Rect, id: Id, value: &str, palette: Palette) {
    let mut text = value;
    ui.put(
        rect,
        egui::TextEdit::singleline(&mut text)
            .id(id)
            .interactive(false)
            .font(FontId::new(14.0, fonts::regular()))
            .text_color(palette.muted)
            .desired_width(rect.width().max(20.0)),
    );
}

fn text_area_rect(row: Rect, control_width: f32, height: f32, extra_height: f32) -> Rect {
    let width = control_width.max(0.0).min((row.width() - ROW_PAD_X * 2.0).max(0.0));
    let top = if row_stacked(row.width(), control_width) {
        row.bottom() - ROW_PAD_Y - extra_height - height
    } else {
        row_axis_y(row, extra_height) - height * 0.5
    };
    Rect::from_min_size(
        Pos2::new(row.right() - ROW_PAD_X - width, top),
        Vec2::new(width, height),
    )
}

fn text_area_at(ui: &mut Ui, rect: Rect, id: Id, value: &mut String, hint: &str, palette: Palette) {
    ui.put(
        rect,
        egui::TextEdit::multiline(value)
            .id(id)
            .desired_rows(3)
            .desired_width(rect.width().max(20.0))
            .hint_text(hint.to_owned())
            .font(FontId::new(13.5, fonts::regular()))
            .text_color(palette.ink),
    );
}

// ---- General ----------------------------------------------------------------------------------

struct Preference<T, const N: usize> {
    id: &'static str,
    values: [T; N],
    options: [SegOption<'static>; N],
}

impl<T: Copy + Eq, const N: usize> Preference<T, N> {
    fn new(id: &'static str, choices: [(T, SegOption<'static>); N]) -> Self {
        Self {
            id,
            values: choices.map(|(value, _)| value),
            options: choices.map(|(_, option)| option),
        }
    }

    fn size(&self, ui: &Ui) -> Vec2 {
        control_size(widgets::seg_width(ui, &self.options, SegMetrics::settings()))
    }

    fn pick(&self, app: &mut App, ui: &Ui, rect: Rect, palette: Palette, current: T) -> Option<T> {
        let selected = self.values.iter().position(|value| *value == current)?;
        let index = seg_at(
            app,
            ui,
            rect,
            SegControl {
                options: &self.options,
                selected,
                metrics: SegMetrics::settings(),
                id: self.id,
            },
            palette,
        )?;
        (index != selected).then(|| self.values[index])
    }
}

fn draw_general_page(app: &mut App, ui: &mut Ui, state: &mut SettingsState, width: f32, palette: Palette) {
    let language = app.cfg.language;
    section_head(
        app,
        ui,
        width,
        t(language, "Conversation", "对话"),
        None,
        SectionLead::ColumnTop,
        palette,
    );
    let off = text_segment(t(language, "Off", "关闭"));
    let estimates = Preference::new(
        "settings-token-estimation",
        [
            (TokenEstimation::Fast, text_segment(t(language, "Fast", "快速"))),
            (TokenEstimation::Typical, text_segment(t(language, "Typical", "常规"))),
        ],
    );
    let updates = Preference::new(
        "settings-progress-updates",
        [
            (ProgressUpdates::Off, off),
            (
                ProgressUpdates::InjectOnly,
                text_segment(t(language, "Inject only", "仅注入")),
            ),
            (ProgressUpdates::On, text_segment(t(language, "On", "开启"))),
        ],
    );
    let titles = Preference::new(
        "settings-auto-titles",
        [
            (AutoTitles::Off, off),
            (
                AutoTitles::FirstMessage,
                SegOption {
                    label: t(language, "First user message only", "仅首条用户消息"),
                    glyph: Some("message-first"),
                },
            ),
            (
                AutoTitles::PerMessage,
                SegOption {
                    label: t(language, "Every user message", "每条用户消息"),
                    glyph: Some("message-each"),
                },
            ),
        ],
    );
    let specs = [
        RowSpec {
            title: t(language, "Open files in", "用哪个编辑器打开"),
            desc: Some(t(
                language,
                "The editor that Open in editor uses",
                "“在编辑器中打开”使用的编辑器",
            )),
            control: control_size(163.0),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Token estimation", "Token 估算方式"),
            desc: Some(t(
                language,
                "Fast estimates from character counts; Typical estimates with o200k. Neither changes usage reported by the provider.",
                "“快速”按字符数估算，“常规”使用 o200k 估算。两者都不影响服务商上报的用量。",
            )),
            control: estimates.size(ui),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Progress updates", "进度提示"),
            desc: Some(t(
                language,
                "Remind the model to share progress when it goes quiet. On keeps only the counters after use.",
                "长时间没有回复时，提醒模型汇报进度。“开启”在提醒后只保留统计信息；“仅注入”保留完整提醒。",
            )),
            control: updates.size(ui),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Name conversations automatically", "自动命名对话"),
            #[cfg(feature = "fiatlux")]
            desc: Some(t(language, "Manual names are kept.", "手动命名后不再更改。")),
            #[cfg(not(feature = "fiatlux"))]
            desc: Some(t(
                language,
                "Uses the default provider's default model at its lowest reasoning effort. Manual names are kept.",
                "将使用默认服务商的默认模型，推理强度设为最低。手动命名后不再更改。",
            )),
            control: titles.size(ui),
            extra_height: 0.0,
        },
        #[cfg(feature = "fiatlux")]
        RowSpec {
            title: t(
                language,
                "Use local model to name conversations",
                "使用本地模型命名对话",
            ),
            desc: Some(t(
                language,
                "Name conversations with the Fiatlux default model instead of the default provider.",
                "用 Fiatlux 默认模型命名对话，不向默认服务商发送命名请求。",
            )),
            control: control_size(40.0),
            extra_height: 0.0,
        },
    ];
    #[cfg(not(feature = "fiatlux"))]
    let [editor_slot, estimation_slot, updates_slot, titles_slot] = draw_rows(ui, width, &specs, palette);
    #[cfg(feature = "fiatlux")]
    let [editor_slot, estimation_slot, updates_slot, titles_slot] = {
        let count = if app.cfg.auto_titles == AutoTitles::Off { 4 } else { 5 };
        let slots = dynamic_rows(ui, width, &specs[..count], palette);
        if let Some(&slot) = slots.get(4)
            && toggle_at(
                ui,
                slot,
                app.local.prefs.auto_titles,
                Id::unique("fiatlux-auto-titles"),
                palette,
            )
        {
            app.cancel_titles();
            app.local.prefs.auto_titles = !app.local.prefs.auto_titles;
            app.save_local_models();
        }
        [slots[0], slots[1], slots[2], slots[3]]
    };
    // Keep an editor from a hand-written config selectable without allocating two lists.
    let editors = ["code", "cursor", "windsurf", "zed"];
    let labels = ["VS Code", "Cursor", "Windsurf", "Zed", app.cfg.editor.as_str()];
    let selected = editors.iter().position(|id| *id == app.cfg.editor);
    let options = if selected.is_some() {
        &labels[..editors.len()]
    } else {
        &labels[..]
    };
    if let Some(index) = select_at(
        ui,
        editor_slot,
        "settings-editor",
        labels[selected.unwrap_or(editors.len())],
        options,
        palette,
    ) && let Some(editor) = editors.get(index)
    {
        app.cfg.editor = (*editor).to_owned();
        app.save_config();
    }
    if let Some(method) = estimates.pick(app, ui, estimation_slot, palette, app.cfg.token_estimation) {
        app.cfg.token_estimation = method;
        app.save_config();
    }
    if let Some(mode) = updates.pick(app, ui, updates_slot, palette, app.cfg.progress_updates) {
        app.cfg.progress_updates = mode;
        app.save_config();
    }
    if let Some(mode) = titles.pick(app, ui, titles_slot, palette, app.cfg.auto_titles) {
        app.cancel_titles();
        app.cfg.auto_titles = mode;
        app.save_config();
    }
    draw_side_chat(app, ui, state, width, palette);

    section_head(
        app,
        ui,
        width,
        t(language, "Notifications", "通知"),
        None,
        SectionLead::BetweenSections,
        palette,
    );
    let specs = [
        RowSpec {
            title: t(language, "Toast when a reply is ready", "回复就绪时弹出提示"),
            desc: Some(t(
                language,
                "Show an in-app toast when a turn ends while you are elsewhere.",
                "回合结束时你不在窗口前，就在应用内显示一条提示。",
            )),
            control: control_size(40.0),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Play a sound when a reply is ready", "回复就绪时播放提示音"),
            desc: Some(t(
                language,
                "Play a short system sound when a turn ends while you are elsewhere.",
                "回合结束时你不在窗口前，就播放一段短系统提示音。",
            )),
            control: control_size(40.0),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Flash the taskbar", "闪烁任务栏"),
            desc: Some(t(
                language,
                "Request attention when a turn ends while the window is unfocused.",
                "窗口未获得焦点时回合结束，就请求注意。",
            )),
            control: control_size(40.0),
            extra_height: 0.0,
        },
    ];
    let controls = draw_rows(ui, width, &specs, palette);
    let notifications = &mut app.cfg.notifications;
    let mut changed = false;
    for (rect, (id, enabled)) in controls.into_iter().zip([
        ("settings-notify-toast", &mut notifications.toast),
        ("settings-notify-sound", &mut notifications.sound),
        ("settings-notify-taskbar", &mut notifications.taskbar_flash),
    ]) {
        if toggle_at(ui, rect, *enabled, Id::unique(id), palette) {
            *enabled = !*enabled;
            changed = true;
        }
    }
    if changed {
        app.save_config();
    }

    section_head(
        app,
        ui,
        width,
        t(language, "Task Execution", "任务执行"),
        None,
        SectionLead::BetweenSections,
        palette,
    );
    let leave_options = [
        t(language, "Off", "关闭"),
        t(language, "Prevent sleep", "仅阻止睡眠"),
        t(language, "Keep awake", "屏幕常亮"),
    ]
    .map(text_segment);
    let leave_selected = match app.cfg.leave_mode {
        LeaveMode::Off => 0,
        LeaveMode::PreventSleep => 1,
        LeaveMode::KeepAwake => 2,
    };
    let leave_width = seg_width(ui, &leave_options, SegMetrics::settings());
    let specs = [
        RowSpec {
            title: t(language, "Leave mode", "离开模式"),
            desc: Some(t(
                language,
                "Keep Windows awake while tasks are running.",
                "任务运行时保持 Windows 唤醒。",
            )),
            control: control_size(leave_width),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Tool output suggestion", "工具输出建议"),
            desc: Some(t(
                language,
                "Suggest how many tokens to return per shell call. Longer output is not truncated.",
                "建议每次 Shell 调用返回的 token 数。超出建议值不会因此截断。",
            )),
            control: control_size(128.0),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Headless instance cap", "无界面实例上限"),
            desc: Some(t(
                language,
                "Delegated runs allowed at the same time.",
                "允许同时运行的委派任务数量。",
            )),
            control: control_size(128.0),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Request retries", "请求重试"),
            desc: Some(t(
                language,
                "HTTP retries when a request fails before any reply text arrives.",
                "请求在返回任何回复文本前失败时的 HTTP 重试次数。",
            )),
            control: control_size(128.0),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Empty-stream retries", "空响应流重试"),
            desc: Some(t(
                language,
                "Retry an interrupted stream only before any output. Partial replies are never replayed.",
                "仅在没有任何输出时重试中断的响应流；已有部分回复时不会重放请求。",
            )),
            control: control_size(128.0),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Stream silence timeout (ms)", "响应流静默超时（毫秒）"),
            desc: Some(t(
                language,
                "How long the stream may go without response data before it is treated as interrupted.",
                "多久收不到响应数据后，将流视为中断。",
            )),
            control: control_size(128.0),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Retry wait budget (s)", "重试等待预算（秒）"),
            desc: Some(t(
                language,
                "Total retry wait per model call. Zero or fractional seconds are allowed. Leave empty for no cap.",
                "单次模型调用累计重试等待的上限。可填 0 或小数，留空表示不限制。",
            )),
            control: control_size(128.0),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Wait for the network", "等待网络"),
            desc: Some(t(
                language,
                "Wait for a remote connection before output starts. Local services keep their retry limits.",
                "输出开始前等待远程连接恢复；本地服务仍保留各自的重试上限。",
            )),
            control: control_size(40.0),
            extra_height: 0.0,
        },
    ];
    let [leave, integers @ .., budget, network] = draw_rows(ui, width, &specs, palette);
    if let Some(index) = seg_at(
        app,
        ui,
        leave,
        SegControl {
            options: &leave_options,
            selected: leave_selected,
            metrics: SegMetrics::settings(),
            id: "settings-leave-mode",
        },
        palette,
    ) {
        let mode = [LeaveMode::Off, LeaveMode::PreventSleep, LeaveMode::KeepAwake][index];
        if mode != app.cfg.leave_mode {
            app.cfg.leave_mode = mode;
            app.save_config();
        }
    }
    let cfg = &mut app.cfg;
    let mut edited = false;
    let fields = [
        (
            "settings-tool-output",
            &mut state.tool_output_draft,
            "1800",
            1..=u32::MAX,
            &mut cfg.tool_output_suggestion,
        ),
        (
            "settings-headless",
            &mut state.headless_draft,
            "8",
            barehand_core::config::HEADLESS_INSTANCES,
            &mut cfg.headless_max_instances,
        ),
        (
            "settings-request-retries",
            &mut state.request_retries_draft,
            "4",
            0..=100,
            &mut cfg.request_max_retries,
        ),
        (
            "settings-stream-retries",
            &mut state.stream_retries_draft,
            "5",
            0..=100,
            &mut cfg.stream_max_retries,
        ),
        (
            "settings-stream-idle",
            &mut state.idle_timeout_draft,
            "300000",
            1..=86_400_000,
            &mut cfg.stream_idle_timeout_ms,
        ),
    ];
    for (rect, (id, draft, hint, range, saved)) in integers.into_iter().zip(fields) {
        let response = text_input_at(ui, rect, Id::unique(id), draft, hint, false, palette);
        if response.changed()
            && let Ok(value) = draft.trim().parse::<u32>()
            && range.contains(&value)
            && value != *saved
        {
            *saved = value;
            edited = true;
        }
        if response.lost_focus() {
            *draft = saved.to_string();
        }
    }
    let response = text_input_at(
        ui,
        budget,
        Id::unique("settings-retry-budget"),
        &mut state.retry_budget_draft,
        "None",
        false,
        palette,
    );
    if response.changed() {
        let text = state.retry_budget_draft.trim();
        let next = if text.is_empty() {
            Some(None)
        } else {
            text.parse::<f64>()
                .ok()
                .filter(|value| value.is_finite() && *value >= 0.0)
                .map(Some)
        };
        if let Some(next) = next
            && cfg.retry_budget_s != next
        {
            cfg.retry_budget_s = next;
            edited = true;
        }
    }
    if response.lost_focus() {
        state.retry_budget_draft = cfg.retry_budget_s.map(|v| v.to_string()).unwrap_or_default();
    }
    if toggle_at(
        ui,
        network,
        cfg.unbounded_connection_retries,
        Id::unique("settings-wait-network"),
        palette,
    ) {
        cfg.unbounded_connection_retries = !cfg.unbounded_connection_retries;
        edited = true;
    }
    if edited {
        app.save_config();
    }
}

fn draw_side_chat(app: &mut App, ui: &mut Ui, state: &mut SettingsState, width: f32, palette: Palette) {
    let language = app.cfg.language;
    section_head(
        app,
        ui,
        width,
        t(language, "Side Chat", "过问"),
        None,
        SectionLead::BetweenSections,
        palette,
    );
    let metrics = SegMetrics::settings();
    let model = [
        #[cfg(feature = "fiatlux")]
        t(language, "Local", "本地模型"),
        t(language, "Session", "当前会话"),
        t(language, "Default", "默认模型"),
    ]
    .map(text_segment);
    let selected_model = app.cfg.side_chat_model as usize;
    #[cfg(feature = "fiatlux")]
    let selected_model = if app.local.prefs.side_chat {
        0
    } else {
        selected_model + 1
    };
    let context = [
        t(language, "New", "新开上下文"),
        t(language, "Inherit current", "继承当前上下文"),
    ]
    .map(text_segment);
    let effort = ["Medium", t(language, "Current", "当前强度")].map(text_segment);
    let edit_label = t(language, "Edit", "编辑");
    let specs = [
        RowSpec {
            title: t(language, "Model", "选用模型"),
            #[cfg(feature = "fiatlux")]
            desc: Some(t(
                language,
                "Local uses the Fiatlux default model.",
                "选择本地模型时使用 Fiatlux 的默认模型。",
            )),
            #[cfg(not(feature = "fiatlux"))]
            desc: Some(t(
                language,
                "Use the session model or the default provider’s default model.",
                "使用当前会话的模型，或默认提供商的默认模型。",
            )),
            control: control_size(seg_width(ui, &model, metrics)),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Context", "上下文类型"),
            desc: Some(t(
                language,
                "Start fresh or copy the current conversation into Side Chat.",
                "新开上下文，或将当前对话复制到过问中。",
            )),
            control: control_size(seg_width(ui, &context, metrics)),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Reasoning effort", "推理强度"),
            desc: Some(t(
                language,
                "Current follows the model selector. If unavailable, prefer the next higher level.",
                "当前强度跟随模型选择器。若所选档位不可用，优先使用相邻的更高一档。",
            )),
            control: control_size(seg_width(ui, &effort, metrics)),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Default prompt", "默认提示词"),
            desc: Some(t(
                language,
                "The prompt sent by Ctrl+Enter when the composer is empty and the Side Chat lane is idle.",
                "输入框为空且过问空闲时，按 Ctrl+Enter 发送的提示词。",
            )),
            control: control_size(button_width(ui, edit_label, None)),
            extra_height: 0.0,
        },
    ];
    let controls = draw_rows(ui, width, &specs, palette);
    let choices = [
        ("settings-side-model", model.as_slice(), selected_model),
        ("settings-side-context", &context, app.cfg.side_chat_context as usize),
        ("settings-side-effort", &effort, app.cfg.side_chat_effort as usize),
    ];
    for (row, (id, options, selected)) in choices.into_iter().enumerate() {
        let control = SegControl {
            id,
            options,
            selected,
            metrics,
        };
        if let Some(index) = seg_at(app, ui, controls[row], control, palette).filter(|&i| i != selected) {
            match row {
                0 => {
                    #[cfg(feature = "fiatlux")]
                    let index = {
                        app.local.prefs.side_chat = index == 0;
                        app.save_local_models();
                        if index == 0 {
                            continue;
                        }
                        index - 1
                    };
                    app.cfg.side_chat_model = [SideChatModel::Session, SideChatModel::Default][index];
                }
                1 => app.cfg.side_chat_context = [SideChatContext::Fresh, SideChatContext::Inherit][index],
                _ => app.cfg.side_chat_effort = [SideChatEffort::Medium, SideChatEffort::Current][index],
            }
            app.save_config();
        }
    }
    if button_at(
        ui,
        controls[3],
        edit_label,
        ButtonKind::Secondary,
        Id::unique("settings-side-chat-edit"),
        palette,
    ) {
        let text = app
            .cfg
            .side_chat_default_prompt
            .clone()
            .unwrap_or_else(|| super::side_chat::DEFAULT_PROMPT.to_owned());
        state.side_prompt_editor = Some(SidePromptEditor { text, focus: true });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SidePromptDialogAction {
    Keep,
    Save,
    Cancel,
}

fn side_prompt_config_value(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        // An explicitly empty prompt is the user's "off" switch for empty Side Chat sends.
        Some(String::new())
    } else if text == super::side_chat::DEFAULT_PROMPT {
        None
    } else {
        Some(text.to_owned())
    }
}

fn draw_side_prompt_editor(app: &mut App, ctx: &Context, state: &mut SettingsState, area: Rect) {
    let Some(mut editor) = state.side_prompt_editor.take() else {
        return;
    };
    let palette = app.palette;
    let language = app.cfg.language;
    let title = t(language, "Edit default prompt", "编辑默认提示词");
    let description = t(
        language,
        "The prompt sent by Ctrl+Enter when the composer is empty and the Side Chat lane is idle.",
        "输入框为空且过问空闲时，按 Ctrl+Enter 发送的提示词。",
    );
    let placeholder = t(
        language,
        "Left blank - nothing will be sent by Ctrl+Enter with the composer empty.",
        "留空后，输入框为空时按 Ctrl+Enter 将不发送任何内容。",
    );
    let use_default_label = t(language, "Use default", "使用默认");
    let cancel_label = t(language, "Cancel", "取消");
    let save_label = t(language, "Save", "保存");
    let input_id = Id::unique("settings-side-prompt-input");
    let mut text = editor.text;
    let mut focus = editor.focus;
    let (action, dismissed) = pages::form_popup(
        ctx,
        "settings-side-prompt-editor",
        pages::PopupFrame {
            area,
            width: form_width(area.width(), 640.0),
            body_max_height: 260.0,
        },
        palette,
        app.dark,
        |ui, _| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.add(egui::Label::new(
                egui::RichText::new(title)
                    .font(FontId::new(15.5, fonts::named(fonts::SEMIBOLD)))
                    .color(palette.ink),
            ));
            ui.add_space(6.0);
            ui.add(egui::Label::new(
                egui::RichText::new(description)
                    .font(FontId::new(13.0, fonts::regular()))
                    .color(palette.muted),
            ));
            ui.add_space(12.0);
            let mut action = SidePromptDialogAction::Keep;
            // The field's surface sits 20 px inside the 14 px rounded sheet: it takes the popover
            // item radius rather than repeating the sheet's own corner.
            let card = egui::Frame::new()
                .fill(palette.fill)
                .stroke(Stroke::new(1.0, palette.hair))
                .corner_radius(barehand_ui::theme::MENU_ITEM_RADIUS)
                .inner_margin(egui::Margin::symmetric(14, 12));
            card.show(ui, |ui| {
                if focus {
                    ctx.memory_mut(|memory| memory.request_focus(input_id));
                }
                let height = (ui.available_height() - 8.0 - CONTROL_HEIGHT).clamp(0.0, 200.0);
                egui::ScrollArea::vertical()
                    .id_salt("settings-side-prompt-scroll")
                    .max_height(height)
                    .min_scrolled_height(0.0)
                    .scroll_bar_visibility(widgets::scroll_bar_visibility(ctx))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let response = ui.add(
                            egui::TextEdit::multiline(&mut text)
                                .id(input_id)
                                .frame(egui::Frame::NONE)
                                .margin(egui::Margin::ZERO)
                                .desired_width(f32::INFINITY)
                                .desired_rows(7)
                                .hint_text(placeholder)
                                .font(FontId::new(13.5, fonts::regular()))
                                .text_color(palette.ink),
                        );
                        if response.has_focus() {
                            focus = false;
                        }
                    });
                ui.add_space(8.0);
                let row_width = ui.available_width();
                let (row_rect, _) = ui.allocate_exact_size(Vec2::new(row_width, 34.0), Sense::hover());
                let [use_rect, cancel_rect, save_rect] = prompt_actions(row_rect);
                if super::overlays::dialog_button(ui, use_rect, use_default_label, ButtonKind::Secondary, palette) {
                    text = super::side_chat::DEFAULT_PROMPT.to_owned();
                    focus = true;
                }
                if super::overlays::dialog_button(ui, cancel_rect, cancel_label, ButtonKind::Secondary, palette) {
                    action = SidePromptDialogAction::Cancel;
                }
                if super::overlays::dialog_button(ui, save_rect, save_label, ButtonKind::Primary, palette) {
                    action = SidePromptDialogAction::Save;
                }
            });
            action
        },
    );
    let action = if dismissed {
        SidePromptDialogAction::Cancel
    } else {
        action
    };
    match action {
        SidePromptDialogAction::Save => {
            app.cfg.side_chat_default_prompt = side_prompt_config_value(&text);
            app.save_config();
            state.side_prompt_editor = None;
        }
        SidePromptDialogAction::Cancel => {
            state.side_prompt_editor = None;
        }
        SidePromptDialogAction::Keep => {
            editor.text = text;
            editor.focus = focus;
            state.side_prompt_editor = Some(editor);
        }
    }
}

// ---- Appearance -------------------------------------------------------------------------------

/// The first category heading on the page stays "Interface" while the rail/tab is "Appearance".
const APPEARANCE_SECTION: (&str, &str) = ("Interface", "界面");

fn draw_appearance_page(app: &mut App, ui: &mut Ui, width: f32, palette: Palette) {
    let language = app.cfg.language;
    section_head(
        app,
        ui,
        width,
        t(language, APPEARANCE_SECTION.0, APPEARANCE_SECTION.1),
        None,
        SectionLead::ColumnTop,
        palette,
    );

    let theme_options = [
        SegOption {
            label: t(language, "System", "跟随系统"),
            glyph: Some("monitor"),
        },
        SegOption {
            label: t(language, "Light", "浅色"),
            glyph: Some("sun"),
        },
        SegOption {
            label: t(language, "Dark", "深色"),
            glyph: Some("moon"),
        },
    ];
    let density_options = [t(language, "Comfortable", "宽松"), t(language, "Compact", "紧凑")].map(text_segment);
    let language_options = i18n::OPTIONS.map(|(label, _)| text_segment(label));
    let font_options = [
        t(language, "System", "系统"),
        t(language, "Serif", "衬线"),
        t(language, "Monospace", "等宽"),
    ];
    let theme_selected = match app.cfg.theme {
        ThemeMode::System => 0,
        ThemeMode::Light => 1,
        ThemeMode::Dark => 2,
    };
    let density_selected = match app.cfg.density {
        Density::Comfortable => 0,
        Density::Compact => 1,
    };
    let language_selected = i18n::option_index(language);
    let font_selected = match app.cfg.font {
        FontChoice::System => 0,
        FontChoice::Serif => 1,
        FontChoice::Mono => 2,
    };

    let theme_width = seg_width(ui, &theme_options, SegMetrics::settings());
    let density_width = seg_width(ui, &density_options, SegMetrics::settings());
    let language_width = seg_width(ui, &language_options, SegMetrics::settings());
    let specs = [
        RowSpec {
            title: t(language, "Theme", "主题"),
            desc: Some(t(
                language,
                "System follows your computer's light or dark setting",
                "跟随系统时按电脑的浅色或深色设置",
            )),
            control: control_size(theme_width),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Language", "语言"),
            desc: Some(t(
                language,
                "The language Settings uses. Other parts of the interface follow page by page.",
                "设置界面使用的语言，其余界面会逐页跟进。",
            )),
            control: control_size(language_width),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Density", "密度"),
            desc: Some(t(
                language,
                "Room between lines of lists and messages",
                "列表与消息行之间的留白",
            )),
            control: control_size(density_width),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Show provider in menu", "在菜单中显示服务商"),
            desc: Some(t(
                language,
                "Show the active provider next to Settings",
                "在设置旁显示当前服务商",
            )),
            control: control_size(40.0),
            extra_height: 0.0,
        },
    ];
    let controls = draw_rows(ui, width, &specs, palette);
    if let Some(index) = seg_at(
        app,
        ui,
        controls[0],
        SegControl {
            options: &theme_options,
            selected: theme_selected,
            metrics: SegMetrics::settings(),
            id: "settings-theme",
        },
        palette,
    ) {
        app.cfg.theme = [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark][index];
        app.save_config();
        app.apply_theme(ui.ctx());
    }
    if let Some(index) = seg_at(
        app,
        ui,
        controls[1],
        SegControl {
            options: &language_options,
            selected: language_selected,
            metrics: SegMetrics::settings(),
            id: "settings-language",
        },
        palette,
    ) {
        let picked = i18n::OPTIONS[index].1;
        if picked != app.cfg.language {
            app.cfg.language = picked;
            app.menubar_filter_last_query.clear();
            app.menubar_filter_search.invalidate();
            app.save_config();
            app.notify(
                i18n::t(picked, "Language: English", "语言：简体中文"),
                3.0,
                Some(ToastMark::Success),
            );
        }
    }
    if let Some(index) = seg_at(
        app,
        ui,
        controls[2],
        SegControl {
            options: &density_options,
            selected: density_selected,
            metrics: SegMetrics::settings(),
            id: "settings-density",
        },
        palette,
    ) {
        app.cfg.density = [Density::Comfortable, Density::Compact][index];
        app.save_config();
    }
    if toggle_at(
        ui,
        controls[3],
        app.cfg.show_menubar_provider,
        Id::unique("settings-menubar-provider"),
        palette,
    ) {
        app.cfg.show_menubar_provider = !app.cfg.show_menubar_provider;
        app.save_config();
    }

    draw_menubar_limits(app, ui, width, palette);

    section_head(
        app,
        ui,
        width,
        t(language, "Text", "文字"),
        None,
        SectionLead::BetweenSections,
        palette,
    );
    let sizes = [
        (12.0_f32, "12 px"),
        (13.0, "13 px"),
        (14.0, "14 px"),
        (15.0, "15 px"),
        (16.0, "16 px"),
        (17.0, "17 px"),
        (18.0, "18 px"),
        (20.0, "20 px"),
        (22.0, "22 px"),
    ];
    let size_selected = sizes
        .iter()
        .position(|(size, _)| (*size - app.cfg.font_size).abs() < 0.01)
        .unwrap_or(2);
    let specs = [
        RowSpec {
            title: t(language, "Font", "字体"),
            desc: Some(t(
                language,
                "Of conversations and the message box",
                "用于对话与消息输入框",
            )),
            control: control_size(163.0),
            extra_height: 0.0,
        },
        RowSpec {
            title: t(language, "Font size", "字号"),
            desc: None,
            control: control_size(163.0),
            extra_height: 0.0,
        },
    ];
    let controls = draw_rows(ui, width, &specs, palette);
    if let Some(index) = select_at(
        ui,
        controls[0],
        "settings-font",
        font_options[font_selected],
        &font_options,
        palette,
    ) {
        app.cfg.font = [FontChoice::System, FontChoice::Serif, FontChoice::Mono][index];
        app.save_config();
    }
    let size_options = sizes.map(|(_, label)| label);
    if let Some(index) = select_at(
        ui,
        controls[1],
        "settings-font-size",
        size_options[size_selected],
        &size_options,
        palette,
    ) {
        app.cfg.font_size = sizes[index].0;
        app.save_config();
    }
}

fn draw_menubar_limits(app: &mut App, ui: &mut Ui, width: f32, palette: Palette) {
    use barehand_core::config::{MENUBAR_LIMIT_MAX, MENUBAR_LIMIT_MIN, MenubarLimits};
    let language = app.cfg.language;
    // Keep the heading height (and the stepper under the pointer) stable after the first edit.
    let reset = Some((t(language, "Reset", "重置"), None, Id::unique("menubar-limits-reset")));
    if section_head(
        app,
        ui,
        width,
        t(language, "Menu", "菜单"),
        reset,
        SectionLead::BetweenSections,
        palette,
    ) && !app.cfg.menubar_limits.is_default()
    {
        app.cfg.menubar_limits = MenubarLimits::default();
        app.save_config();
    }
    let specs = [
        (
            t(language, "Conversations", "对话"),
            t(
                language,
                "Recent conversations outside projects",
                "显示多少条不属于项目的最近对话",
            ),
        ),
        (
            t(language, "Sessions per project", "每个项目的会话"),
            t(
                language,
                "Recent sessions in each expanded project",
                "每个展开的项目显示多少条最近会话",
            ),
        ),
        (
            t(language, "Projects", "项目"),
            t(
                language,
                "Projects shown before View all",
                "点击「查看全部」前显示多少个项目",
            ),
        ),
    ]
    .map(|(title, desc)| RowSpec {
        title,
        desc: Some(desc),
        control: control_size(132.0),
        extra_height: 0.0,
    });
    let controls = draw_rows(ui, width, &specs, palette);
    let limits = &mut app.cfg.menubar_limits;
    let fields = [
        ("conversations", &mut limits.conversations),
        ("sessions", &mut limits.sessions),
        ("projects", &mut limits.projects),
    ];
    let mut save = false;
    for ((name, value), rect) in fields.into_iter().zip(controls) {
        let id = Id::unique(("menubar-limit", name));
        let side = CONTROL_HEIGHT.min(rect.width() / 3.0);
        let minus = Rect::from_min_size(rect.min, Vec2::new(side, CONTROL_HEIGHT));
        let plus = minus.translate(Vec2::new(rect.width() - side, 0.0));
        let field = rect.shrink2(Vec2::new(side + 6.0, 0.0));
        // The enclosing card has already advanced the column past all three rows.
        // A put here would rewind it to the bottom of the last inset control.
        let response = ui
            .place(
                field,
                egui::DragValue::new(value)
                    .range(MENUBAR_LIMIT_MIN..=MENUBAR_LIMIT_MAX)
                    .min_size(field.size())
                    .update_while_editing(false),
            )
            .on_hover_text(t(
                language,
                "Drag or click to enter a number from 1 to 60",
                "拖动调整，或点击输入 1 到 60 之间的数字",
            ));
        // Reflect a drag immediately, but don't queue a config write on every frame.
        save |= response.drag_stopped() || (response.changed() && !response.dragged());
        if button_at_enabled(
            ui,
            minus,
            "−",
            ButtonKind::Secondary,
            id.with("minus"),
            palette,
            *value > MENUBAR_LIMIT_MIN,
        ) {
            *value -= 1;
            save = true;
        }
        if button_at_enabled(
            ui,
            plus,
            "+",
            ButtonKind::Secondary,
            id.with("plus"),
            palette,
            *value < MENUBAR_LIMIT_MAX,
        ) {
            *value += 1;
            save = true;
        }
    }
    if save {
        app.save_config();
        ui.ctx().request_repaint();
    }
}

// ---- Models -----------------------------------------------------------------------------------

/// A stable key for one Models subpage's entrance and remembered exit snapshot.
fn models_view_key(view: ModelsView) -> &'static str {
    match view {
        ModelsView::List => "settings-models-list",
        ModelsView::PickService => "settings-models-pick",
        ModelsView::Form => "settings-models-form",
    }
}

/// Replace a remembered exit snapshot with an invisible shape so the ghost is released at once.
fn forget_snapshot(ctx: &Context, layer: egui::LayerId, id: Id) {
    let painter = ctx.layer_painter(layer);
    let start = motion::mark(ctx, layer);
    painter.add(egui::Shape::Noop);
    let end = motion::mark(ctx, layer);
    motion::remember_slide(ctx, id, layer, start..end, Vec2::ZERO, motion::SLIDE_SECONDS);
}

fn draw_models_page(app: &mut App, ui: &mut Ui, state: &mut SettingsState, width: f32, palette: Palette) {
    let hero = hero_info(app);
    draw_hero(app, ui, width, hero.as_ref(), palette);

    // The hero stays put. Only the subpage below it enters and exits, so the list or form swaps
    // as a crossfade: the old page's last full frame fades and lifts while the new one fades and
    // rises into place. Both are paint-only transforms, leaving hit rectangles and focus alone.
    let drawn_view = ModelsView::of(state);
    if state.models_view_last != Some(drawn_view) {
        state.models_enter_sign = models_enter_sign(state.models_view_last, drawn_view);
        state.models_view_last = Some(drawn_view);
    }
    let layer = ui.layer_id();
    let start = motion::mark(ui.ctx(), layer);
    let entrance = motion::Entrance::swift(Id::unique(("settings-models-enter", models_view_key(drawn_view))));
    let opacity = entrance.opacity(ui.ctx());
    ui.scope(|ui| {
        ui.multiply_opacity(opacity);
        draw_models_view(app, ui, state, width, palette, hero.as_ref());
    });
    let end = motion::mark(ui.ctx(), layer);
    let target_view = ModelsView::of(state);
    if target_view == drawn_view {
        // Keep a full-frame snapshot current. On a change frame the snapshot is deliberately not
        // refreshed: the previous complete frame is what the exit replay should show.
        motion::remember_slide(
            ui.ctx(),
            Id::unique(("settings-models-page", models_view_key(drawn_view))),
            layer,
            start..end,
            Vec2::new(0.0, -motion::RISE_FROM),
            motion::SLIDE_SECONDS,
        );
    }
    entrance.settle(
        ui.ctx(),
        layer,
        start,
        Vec2::new(0.0, state.models_enter_sign * motion::RISE_FROM),
    );
}

fn draw_models_view(
    app: &mut App,
    ui: &mut Ui,
    state: &mut SettingsState,
    width: f32,
    palette: Palette,
    hero: Option<&HeroInfo>,
) {
    let language = app.cfg.language;
    if let Some(form) = state.connection_form.clone() {
        draw_connection_form(app, ui, state, &form, width, palette);
        return;
    }

    if state.pick_service {
        let has_items = !connection_rows(app, hero).is_empty();
        let cancel = has_items.then_some(("Cancel", None, Id::unique("settings-add-cancel")));
        let cancel = cancel.map(|(label, icon, id)| (t(language, label, "取消"), icon, id));
        if section_head(
            app,
            ui,
            width,
            t(language, "Add a connection", "添加连接"),
            cancel,
            SectionLead::BetweenSections,
            palette,
        ) {
            leave_form_to_list(state);
        }
        let lede = layout_text(
            ui.ctx(),
            t(
                language,
                "Choose the service you have an account with.",
                "选择你已拥有账号的服务。",
            ),
            FontId::new(13.0, fonts::regular()),
            palette.muted,
            width,
            Some(13.0 * 1.55),
        );
        let lede_h = lede.size().y;
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, lede_h), Sense::hover());
        ui.painter().galley(rect.min, lede, Color32::PLACEHOLDER);
        ui.add_space(14.0);
        let clicked = draw_service_grid(app, ui, width, palette);
        if let Some(service_id) = clicked {
            // Custom profiles choose their own Provider ID; never auto-number them.
            let connection_id = if service_id == "custom" {
                String::new()
            } else {
                next_connection_id(app, &service_id)
            };
            start_form(app, state, &connection_id, &service_id, false);
        }
        return;
    }

    let rows = connection_rows(app, hero);
    let add = Some((
        t(language, "Add connection", "添加连接"),
        Some("plus"),
        Id::unique("settings-add-connection"),
    ));
    if section_head(
        app,
        ui,
        width,
        t(language, "Your connections", "你的连接"),
        add,
        SectionLead::BetweenSections,
        palette,
    ) {
        state.pick_service = true;
        state.status = None;
    }
    if rows.is_empty() {
        empty_card(ui, width, palette, t(language, "No connections yet.", "还没有连接。"));
        return;
    }
    let clicked = draw_connection_rows(app, ui, width, &rows, palette);
    if let Some(connection_id) = clicked {
        let service_id = rows
            .iter()
            .find(|row| row.connection_id == connection_id)
            .map(|row| row.service_id.clone())
            .unwrap_or_else(|| connection_id.clone());
        start_form(app, state, &connection_id, &service_id, true);
    }
}

fn hero_info(app: &App) -> Option<HeroInfo> {
    let language = app.cfg.language;
    let default_pair = app.cfg.default_model().and_then(|reference| {
        let connection = app.connections.iter().find(|c| c.id == reference.provider)?;
        let model = connection.models.iter().find(|m| m.id == reference.model)?;
        Some((connection, model))
    });
    let pair = default_pair.or_else(|| {
        let connection = app
            .connections
            .iter()
            .find(|c| c.config.is_some() && c.service.supported && !c.models.is_empty())
            .or_else(|| {
                app.connections
                    .iter()
                    .find(|c| c.service.supported && !c.models.is_empty())
            })?;
        let model = connection
            .default_model
            .as_deref()
            .and_then(|id| connection.models.iter().find(|m| m.id == id))
            .or_else(|| connection.models.first())?;
        Some((connection, model))
    })?;
    let (connection, model) = pair;
    let (status, ready) = connection_status(connection, language);
    Some(HeroInfo {
        connection_id: connection.id.clone(),
        service_id: connection.service.id.to_owned(),
        service_name: connection.label.clone(),
        model_label: if model.label.trim().is_empty() {
            model.id.clone()
        } else {
            model.label.clone()
        },
        status,
        ready,
    })
}

struct HeroInfo {
    connection_id: String,
    service_id: String,
    service_name: String,
    model_label: String,
    status: String,
    ready: bool,
}

fn connection_status(connection: &crate::connections::ResolvedConnection, language: Language) -> (String, bool) {
    if connection.connected {
        return (t(language, "Ready", "就绪").to_owned(), true);
    }
    let status = if !connection.service.supported {
        t(language, "Not available yet", "暂不可用")
    } else if connection.config.as_ref().is_some_and(|config| !config.enabled) {
        t(language, "Disabled", "已停用")
    } else if connection.base_url.trim().is_empty() {
        t(language, "Needs an API address", "需要 API 地址")
    } else {
        match connection.service.auth {
            ServiceAuth::ApiKey => {
                if connection.missing_api_key() {
                    t(language, "Needs an API key", "需要 API 密钥")
                } else {
                    t(language, "Not ready", "未就绪")
                }
            }
            ServiceAuth::OAuth => t(language, "Needs you to sign in", "需要登录"),
            ServiceAuth::Cloud => t(language, "Needs a Google sign-in", "需要 Google 登录"),
        }
    };
    (status.to_owned(), false)
}

const HERO_MIN_HEIGHT: f32 = 115.875;
const HERO_PAD_Y: f32 = 20.0;

/// The hero's three wrapped lines and the height their ink needs. A long model label or a narrow
/// sheet can wrap any of them, so the card measures this instead of assuming one line each.
struct HeroText {
    eyebrow: Arc<egui::Galley>,
    label: Arc<egui::Galley>,
    status: Arc<egui::Galley>,
    content_height: f32,
}

fn hero_text(
    ctx: &Context,
    width: f32,
    language: Language,
    model_label: &str,
    status_text: &str,
    palette: Palette,
) -> HeroText {
    let eyebrow = layout_text(
        ctx,
        t(language, "New conversations use", "新对话使用"),
        FontId::new(12.0, fonts::regular()),
        palette.muted,
        width,
        Some(12.0 * 1.55),
    );
    let label = layout_text_tracking(
        ctx,
        model_label,
        FontId::new(18.0, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        width,
        Some(18.0 * 1.55),
        -0.18,
    );
    let status = layout_text(
        ctx,
        status_text,
        FontId::new(12.5, fonts::regular()),
        palette.muted,
        width,
        Some(12.5 * 1.55),
    );
    let content_height = eyebrow.size().y + 3.0 + label.size().y + 5.0 + status.size().y;
    HeroText {
        eyebrow,
        label,
        status,
        content_height,
    }
}

fn hero_card_height(text: &HeroText) -> f32 {
    (HERO_PAD_Y * 2.0 + 1.0 + text.content_height).max(HERO_MIN_HEIGHT)
}

fn draw_hero(app: &mut App, ui: &mut Ui, width: f32, hero: Option<&HeroInfo>, palette: Palette) {
    let text = hero.map(|hero| {
        let text_x = 22.0 + 40.0 + 16.0;
        let text_width = (width - 22.0 - text_x).max(0.0);
        let status_text = format!("{} · {}", hero.service_name, hero.status);
        hero_text(
            ui.ctx(),
            text_width,
            app.cfg.language,
            &hero.model_label,
            &status_text,
            palette,
        )
    });
    let card_h = text.as_ref().map_or(HERO_MIN_HEIGHT, hero_card_height);
    let (card, _) = ui.allocate_exact_size(Vec2::new(width, card_h), Sense::hover());
    ui.painter().rect_filled(card, CARD_RADIUS, set_card(palette));
    ui.painter()
        .rect_stroke(card, CARD_RADIUS, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
    let painter = ui.painter().clone();
    if let (Some(hero), Some(text)) = (hero, text) {
        let mark_box = Rect::from_center_size(
            Pos2::new(card.left() + 22.0 + 20.0, card.center().y),
            Vec2::new(40.0, 40.0),
        );
        draw_connection_mark(
            &mut app.icons,
            ui,
            mark_box,
            &hero.service_id,
            &hero.service_name,
            app.cfg.connections.get(&hero.connection_id),
            palette,
        );
        let text_x = card.left() + 22.0 + 40.0 + 16.0;
        let mut y = card.top() + HERO_PAD_Y + 1.0;
        let eyebrow_height = text.eyebrow.size().y;
        painter.galley(Pos2::new(text_x, y), text.eyebrow, Color32::PLACEHOLDER);
        y += eyebrow_height + 3.0;
        let label_height = text.label.size().y;
        painter.galley(Pos2::new(text_x, y), text.label, Color32::PLACEHOLDER);
        y += label_height + 5.0;
        let dot = Pos2::new(text_x + 3.5, y + text.status.size().y * 0.5);
        painter.circle_filled(dot, 3.5, if hero.ready { palette.ok } else { palette.amber });
        painter.galley(Pos2::new(text_x + 14.0, y), text.status, Color32::PLACEHOLDER);
    } else {
        let text = layout_text(
            ui.ctx(),
            "No model is set up yet. Pick a service below to start.",
            FontId::new(14.0, fonts::regular()),
            palette.soft,
            width - 44.0,
            Some(14.0 * 1.55),
        );
        painter.galley(
            barehand_ui::widgets::text_band_centered_top(&text, card.left() + 22.0, card.center().y),
            text,
            Color32::PLACEHOLDER,
        );
    }
}

const PROFILE_COLORS: [&str; 6] = ["#5379C7", "#258879", "#B76534", "#9455B4", "#BF5266", "#536178"];

fn profile_color(value: &str) -> Option<Color32> {
    let value = value.trim();
    (value.len() == 7 && value.starts_with('#'))
        .then(|| Color32::from_hex(value).ok())
        .flatten()
}

/// Same identity in the menu and the connection list, independent of the
/// selected model. Model rows still show the model's own mark.
pub(super) fn draw_connection_mark(
    icons: &mut barehand_ui::icons::IconCache,
    ui: &Ui,
    rect: Rect,
    service: &str,
    label: &str,
    profile: Option<&ConnectionConfig>,
    palette: Palette,
) {
    let icon = profile.and_then(|c| c.icon.as_deref()).unwrap_or_default().trim();
    let color = profile.and_then(|c| profile_color(c.color.as_deref()?));
    if icon.is_empty()
        && color.is_none()
        && let Some(mark) = service_mark(service)
    {
        icons.paint_mark(ui.ctx(), ui.painter(), mark, rect.shrink(2.0), palette.ink);
        return;
    }
    let color = color.unwrap_or_else(|| {
        let index = egui::util::hash(label) as usize % PROFILE_COLORS.len();
        profile_color(PROFILE_COLORS[index]).unwrap_or(palette.fill_strong)
    });
    let text = if icon.is_empty() {
        label
            .trim()
            .chars()
            .next()
            .unwrap_or('?')
            .to_ascii_uppercase()
            .to_string()
    } else {
        icon.chars().take(2).collect()
    };
    let ink = if egui::Rgba::from(color).intensity() > 0.18 {
        Color32::BLACK
    } else {
        Color32::WHITE
    };
    let size = rect.height() - 2.0;
    let font_size = size * if text.chars().count() > 1 { 0.40 } else { 0.56 };
    let letter = widgets::line(
        ui.ctx(),
        &text,
        fonts::font_named(font_size, fonts::READING_HEADING),
        ink,
    );
    ui.painter().rect_filled(rect.shrink(1.0), size * 0.3, color);
    widgets::paint_galley_text_band_centered(
        ui.painter(),
        rect.center().x - letter.size().x * 0.5,
        rect.center().y,
        letter,
    );
}

fn draw_service_mark(
    app: &mut App,
    ui: &Ui,
    service_id: &str,
    model: Option<(&str, &str)>,
    box_rect: Rect,
    large: bool,
    palette: Palette,
) {
    let mark = model
        .and_then(|(model_id, label)| super::model_picker::model_mark(model_id, label))
        .or_else(|| service_mark(service_id));
    if let Some(mark) = mark {
        let size = if large { 34.0 } else { 24.0 };
        app.icons.paint_mark(
            ui.ctx(),
            ui.painter(),
            mark,
            Rect::from_center_size(box_rect.center(), Vec2::new(size, size)),
            palette.ink,
        );
        return;
    }
    let name = SERVICES
        .iter()
        .find(|service| service.id == service_id)
        .map(|service| service.name)
        .unwrap_or(service_id);
    let initial: String = name
        .chars()
        .next()
        .map(|character| character.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_owned());
    let diameter = if large { 36.0 } else { 24.0 };
    let font_size = if large { 16.0 } else { 12.5 };
    let painter = ui.painter();
    painter.circle_filled(box_rect.center(), diameter * 0.5, palette.fill);
    let letter = layout_text(
        ui.ctx(),
        &initial,
        FontId::new(font_size, fonts::regular()),
        palette.muted,
        diameter,
        None,
    );
    // The letter's line box, not its default-leading bounds, shares the circle's centre.
    widgets::paint_galley_text_band_centered(
        painter,
        box_rect.center().x - letter.size().x * 0.5,
        box_rect.center().y,
        letter,
    );
}

/// Services offered when adding a connection. Only real sign-ins and the one custom entry remain;
/// manual API-address/key presets are configured through `Custom API`.
fn addable_services() -> [&'static ServiceDef; 5] {
    ["chatgpt", "copilot", "vertex", "vertex-claude", "custom"].map(|id| {
        SERVICES
            .iter()
            .find(|service| service.id == id)
            .expect("registered built-in service")
    })
}

fn draw_service_grid(app: &mut App, ui: &mut Ui, width: f32, palette: Palette) -> Option<String> {
    let gap = 10.0;
    let columns = (((width + gap) / (196.0 + gap)).floor() as usize).max(1);
    let tile_w = (width - gap * (columns.saturating_sub(1)) as f32) / columns as f32;
    let mut clicked = None;
    let services = addable_services().map(|service| {
        let is_copilot = service.id == "copilot";
        let name = if is_copilot { "GitHub Copilot" } else { service.name };
        let text_w = (tile_w - 2.0 - 28.0 - 28.0 - 12.0).max(40.0);
        let title = layout_text(
            ui.ctx(),
            name,
            FontId::new(13.5, fonts::named(fonts::SEMIBOLD)),
            palette.ink,
            text_w,
            Some(13.5 * 1.55),
        );
        let subtitle = layout_text(
            ui.ctx(),
            t(
                app.cfg.language,
                service.subtitle,
                match service.id {
                    "chatgpt" => "使用你的 ChatGPT 套餐",
                    "copilot" => "使用你的 Copilot 订阅",
                    "vertex" | "vertex-claude" => "通过 Google Cloud 登录",
                    "custom" => "连接兼容的 API 地址",
                    _ => service.subtitle,
                },
            ),
            FontId::new(12.0, fonts::regular()),
            palette.muted,
            text_w,
            Some(12.0 * 1.55),
        );
        (service, title, subtitle)
    });
    for (index, row) in services.chunks(columns).enumerate() {
        if index > 0 {
            ui.add_space(gap);
        }
        let max_content = row
            .iter()
            .map(|(_, title, subtitle)| title.size().y + 2.0 + subtitle.size().y)
            .fold(0.0, f32::max);
        let row_h = max_content + 28.0 + 2.0;
        let (row_rect, _) = ui.allocate_exact_size(Vec2::new(width, row_h), Sense::hover());
        for (column, (service, title, subtitle)) in row.iter().enumerate() {
            let tile = Rect::from_min_size(
                Pos2::new(row_rect.left() + column as f32 * (tile_w + gap), row_rect.top()),
                Vec2::new(tile_w, row_h),
            );
            let response = ui
                .interact(tile, Id::unique(("settings-service-tile", service.id)), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            let painter = ui.painter();
            let emphasis = barehand_ui::motion::hover(
                ui.ctx(),
                response.id.with("tile"),
                response.hovered() || response.has_focus(),
            );
            painter.rect_filled(tile, 14.0, mix(set_card(palette), palette.ink, 0.03 * emphasis));
            let border = palette
                .hair
                .lerp_to_gamma(super::with_alpha(palette.ink, 0.22), emphasis);
            painter.rect_stroke(tile, 14.0, Stroke::new(1.0, border), StrokeKind::Inside);
            let mark_box = Rect::from_center_size(
                Pos2::new(tile.left() + 14.0 + 14.0, tile.center().y),
                Vec2::new(28.0, 28.0),
            );
            draw_service_mark(app, ui, service.id, None, mark_box, false, palette);
            // Centre every tile's copy against the tallest copy in the row, so titles and
            // subtitles share a baseline even when one service needs fewer lines.
            let top = tile.center().y - max_content * 0.5;
            let text_x = tile.left() + 14.0 + 28.0 + 12.0;
            widgets::paint_galley_text_band_centered(painter, text_x, top + title.size().y * 0.5, title.clone());
            widgets::paint_galley_text_band_centered(
                painter,
                text_x,
                top + title.size().y + 2.0 + subtitle.size().y * 0.5,
                subtitle.clone(),
            );
            if response.clicked() {
                clicked = Some(service.id.to_owned());
            }
        }
    }
    clicked
}

struct ConnectionRow {
    /// The key in `config.connections`; clicking a row opens this profile.
    connection_id: String,
    /// The service definition, used for the mark and the form.
    service_id: String,
    name: String,
    model_label: String,
    status: String,
    ready: bool,
    is_default: bool,
}

fn connection_rows(app: &App, hero: Option<&HeroInfo>) -> Vec<ConnectionRow> {
    let language = app.cfg.language;
    let active = hero.map(|hero| hero.connection_id.as_str());
    let mut out = Vec::new();
    for connection in &app.connections {
        let is_default = active == Some(connection.id.as_str());
        let discovered = connection.connected && !connection.models.is_empty();
        if connection.config.is_none() && !discovered && !is_default {
            continue;
        }
        let model_label = if is_default {
            hero.map(|hero| hero.model_label.clone()).unwrap_or_default()
        } else {
            connection
                .default_model
                .as_deref()
                .and_then(|id| connection.models.iter().find(|model| model.id == id))
                .map(|model| {
                    if model.label.trim().is_empty() {
                        model.id.clone()
                    } else {
                        model.label.clone()
                    }
                })
                .unwrap_or_default()
        };
        let (status, ready) = connection_status(connection, language);
        out.push(ConnectionRow {
            connection_id: connection.id.clone(),
            service_id: connection.service.id.to_owned(),
            name: connection.label.clone(),
            model_label,
            status,
            ready,
            is_default,
        });
    }
    out
}

fn draw_connection_rows(
    app: &mut App,
    ui: &mut Ui,
    width: f32,
    rows: &[ConnectionRow],
    palette: Palette,
) -> Option<String> {
    let language = app.cfg.language;
    let default_text = t(language, "Default", "默认");
    let default_text_galley = layout_text(
        ui.ctx(),
        default_text,
        FontId::new(12.0, fonts::named(fonts::SEMIBOLD)),
        palette.soft,
        f32::INFINITY,
        None,
    );
    // 8 px on each side of the check mark and its label: the badge's insets are symmetric.
    let badge_w = 8.0 + 13.0 + 5.0 + default_text_galley.size().x + 8.0;
    let dot_galley = layout_text(
        ui.ctx(),
        "·",
        FontId::new(13.0, fonts::regular()),
        palette.faint,
        f32::INFINITY,
        Some(19.5),
    );
    let dot_w = dot_galley.size().x;
    let galleys: Vec<_> = rows
        .iter()
        .map(|row| {
            let text_width = connection_text_width(width, row.is_default, badge_w);
            let title = layout_text(
                ui.ctx(),
                &row.name,
                FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
                palette.ink,
                text_width,
                Some(19.6),
            );
            let status = layout_text(
                ui.ctx(),
                &row.status,
                FontId::new(12.0, fonts::regular()),
                if row.ready { palette.ok } else { palette.amber },
                f32::INFINITY,
                Some(18.0),
            );
            let model = (!row.model_label.trim().is_empty()).then(|| {
                let available = (text_width - status.size().x - dot_w - 16.0).max(20.0);
                layout_text(
                    ui.ctx(),
                    &row.model_label,
                    FontId::new(13.0, fonts::regular()),
                    palette.muted,
                    available,
                    Some(19.5),
                )
            });
            (title, status, model)
        })
        .collect();
    let heights = galleys.iter().map(|(title, status, model)| {
        let detail_h = model
            .as_ref()
            .map_or(status.size().y, |model| model.size().y.max(status.size().y));
        connection_row_height(title.size().y, detail_h)
    });
    let row_rects = allocate_run(ui, width, heights, palette);
    let mut clicked = None;
    for (rect, (row, (title, status_galley, model_galley))) in row_rects.zip(rows.iter().zip(&galleys)) {
        let response = ui
            .interact(
                rect,
                Id::unique(("settings-connection", row.connection_id.as_str())),
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::PointingHand);
        let painter = ui.painter().clone();
        let mark_box = Rect::from_center_size(
            Pos2::new(rect.left() + 20.0 + 14.0, rect.center().y),
            Vec2::new(28.0, 28.0),
        );
        draw_connection_mark(
            &mut app.icons,
            ui,
            mark_box,
            &row.service_id,
            &row.name,
            app.cfg.connections.get(&row.connection_id),
            palette,
        );
        let chevron_left = rect.right() - 20.0 - 15.0;
        let badge_rect = if row.is_default {
            Some(Rect::from_min_size(
                Pos2::new(chevron_left - 14.0 - badge_w, rect.center().y - 13.0),
                Vec2::new(badge_w, 26.0),
            ))
        } else {
            None
        };
        let text_x = rect.left() + 20.0 + 28.0 + 14.0;
        let subtitle_h = model_galley.as_ref().map_or(status_galley.size().y, |model| {
            model.size().y.max(status_galley.size().y)
        });
        let content_h = title.size().y + 2.0 + subtitle_h;
        let top = rect.center().y - content_h * 0.5;
        widgets::paint_galley_text_band_centered(&painter, text_x, top + title.size().y * 0.5, title.clone());
        let sub_axis = top + title.size().y + 2.0 + subtitle_h * 0.5;
        let mut x = text_x;
        if let Some(model_galley) = model_galley {
            let w = model_galley.size().x;
            widgets::paint_galley_text_band_centered(&painter, x, sub_axis, model_galley.clone());
            x += w + 8.0;
            widgets::paint_galley_text_band_centered(&painter, x, sub_axis, dot_galley.clone());
            x += dot_w + 8.0;
        }
        widgets::paint_galley_text_band_centered(&painter, x, sub_axis, status_galley.clone());
        if let Some(badge) = badge_rect {
            painter.rect_filled(badge, 13.0, palette.fill);
            app.icons.paint(
                ui.ctx(),
                &painter,
                "check",
                Rect::from_center_size(
                    Pos2::new(badge.left() + 8.0 + 6.5, badge.center().y),
                    Vec2::new(13.0, 13.0),
                ),
                palette.ok,
            );
            painter.galley(
                Pos2::new(
                    badge.left() + 8.0 + 13.0 + 5.0,
                    barehand_ui::widgets::text_band_centered_top(&default_text_galley, 0.0, badge.center().y).y,
                ),
                default_text_galley.clone(),
                Color32::PLACEHOLDER,
            );
        }
        app.icons.paint(
            ui.ctx(),
            &painter,
            "down",
            Rect::from_center_size(Pos2::new(chevron_left + 7.5, rect.center().y), Vec2::new(15.0, 15.0)),
            palette.faint,
        );
        if response.clicked() {
            clicked = Some(row.connection_id.clone());
        }
    }
    clicked
}

/// The text column left of a connection row's chevron and optional Default badge. It is zero when
/// the row is too narrow; clamping it to a minimum made the title and badge overlap.
fn connection_text_width(row_width: f32, is_default: bool, badge_w: f32) -> f32 {
    let chevron_left = row_width - 20.0 - 15.0;
    let text_right = if is_default {
        chevron_left - 14.0 - badge_w - 14.0
    } else {
        chevron_left - 14.0
    };
    (text_right - (20.0 + 28.0 + 14.0)).max(0.0)
}

/// A connection row can wrap its name and its model label. The 70 px baseline stays while wrapped
/// rows grow to keep both text blocks and the Default badge inside their own row.
fn connection_row_height(title_h: f32, detail_h: f32) -> f32 {
    (title_h + 2.0 + detail_h + ROW_PAD_Y * 2.0).max(70.0)
}

fn draw_connection_form(
    app: &mut App,
    ui: &mut Ui,
    state: &mut SettingsState,
    form: &ConnectionForm,
    width: f32,
    palette: Palette,
) {
    let connection_id = form.id.as_str();
    let service = form.service;
    let language = app.cfg.language;
    let title = if form.editing {
        format!(
            "{} {}",
            t(language, "Edit", "编辑"),
            connection_label(app, connection_id, service.name)
        )
    } else if service.id == "custom" {
        t(language, "Connect Your Custom Service", "连接你的自定义服务").to_owned()
    } else {
        format!("{} {}", t(language, "Connect", "连接"), service.name)
    };
    // OAuth sign-in owns the endpoint (ChatGPT's backend and Copilot's exchanged account
    // endpoint), so its address is never a form field. When adding one, only the sign-in and
    // the saved-model list belong in the form; editing keeps the meaningful defaults.
    let oauth = auth_owns_base(service);
    let minimal = add_form_is_sign_in_only(service, form.editing);
    let can_fetch = model_discovery::supports(service);

    let fetch_label = if state.model_discovery.worker.is_some() {
        t(language, "Fetching models…", "正在获取模型…")
    } else {
        t(language, "Fetch models", "获取模型")
    };
    let actions = [
        (
            fetch_label,
            Some("refresh"),
            Id::unique(("settings-fetch-models", service.id)),
        ),
        (t(language, "Cancel", "取消"), None, Id::unique("settings-form-cancel")),
    ];
    let visible = &actions[usize::from(!can_fetch)..];
    let clicked = section_head_actions(app, ui, width, &title, visible, SectionLead::BetweenSections, palette);
    if can_fetch && clicked == Some(0) && state.model_discovery.worker.is_none() {
        match discovery_target(app, service, state, connection_id) {
            Ok(target) => state.model_discovery.start(ui.ctx(), target),
            Err(message) => {
                state.model_discovery.discard();
                state.model_discovery.set_note(DiscoveryNoteTone::Error, message);
            }
        }
    }
    let cancel = clicked == Some(visible.len() - 1);
    if !service.supported {
        empty_card(
            ui,
            width,
            palette,
            t(
                language,
                "This sign-in is not available in this build.",
                "此版本尚未提供该登录方式。",
            ),
        );
        if cancel {
            leave_form_to_list(state);
        }
        return;
    }

    let has_saved = app.cfg.connections.contains_key(connection_id);
    let deployment = matches!(service.id, "azure-openai" | "azure-claude");
    let base_hint = match service.id {
        "azure-openai" => "https://<resource>.openai.azure.com/openai/v1".to_owned(),
        "azure-claude" => "https://<resource>.services.ai.azure.com/anthropic/v1".to_owned(),
        _ if service.default_base.trim().is_empty() => "https://…/v1".to_owned(),
        _ => service.default_base.to_owned(),
    };
    let base_desc = match service.id {
        _ if state
            .base_draft
            .trim_start()
            .get(..7)
            .is_some_and(|s| s.eq_ignore_ascii_case("http://")) =>
        {
            t(
                language,
                "HTTP sends keys and messages unencrypted. Use only on a trusted local network.",
                "HTTP 会明文传输密钥和消息。仅限可信的本地网络。",
            )
        }
        "azure-openai" => t(
            language,
            "Your Azure OpenAI resource's base address, ending in /openai/v1.",
            "Azure OpenAI 资源的基地址，以 /openai/v1 结尾。",
        ),
        "azure-claude" => t(
            language,
            "Your Foundry resource's base address, ending in /anthropic/v1.",
            "Foundry 资源的基地址，以 /anthropic/v1 结尾。",
        ),
        "bedrock" => t(
            language,
            "The Bedrock runtime address for your AWS region, ending in /anthropic/v1.",
            "你所在 AWS 区域的 Bedrock 运行时地址，以 /anthropic/v1 结尾。",
        ),
        "bedrock-openai" => t(
            language,
            "The Bedrock runtime address for your AWS region, ending in /openai/v1.",
            "你所在 AWS 区域的 Bedrock 运行时地址，以 /openai/v1 结尾。",
        ),
        _ => t(
            language,
            "The service's API address, usually ending in /v1.",
            "服务的 API 地址，通常以 /v1 结尾。",
        ),
    };
    let model_title = if deployment {
        t(language, "Deployment", "部署名")
    } else {
        t(language, "Model", "模型")
    };
    let model_desc = if deployment {
        t(
            language,
            "The name the model was given when it was deployed.",
            "模型部署时使用的名称。",
        )
    } else {
        t(
            language,
            "The model new conversations on this connection use.",
            "此连接上新对话使用的模型。",
        )
    };
    let model_hint = if deployment {
        "Deployment name".to_owned()
    } else if let Some(model_id) = service.default_model {
        let label = service
            .models
            .iter()
            .find(|model| model.id == model_id)
            .map(|model| model.label.to_owned())
            .unwrap_or_else(|| model_id.to_owned());
        format!("Service default ({label})")
    } else {
        "Model ID".to_owned()
    };
    let style_options = ["Chat", "Responses", "Anthropic"].map(text_segment);
    let style_width = seg_width(ui, &style_options, SegMetrics::settings());

    let key_static;
    let key_title = if matches!(service.id, "vertex" | "vertex-claude") {
        t(language, "Google Cloud account", "Google Cloud 账号")
    } else if service.id == "chatgpt" {
        t(language, "ChatGPT account", "ChatGPT 账号")
    } else if service.id == "copilot" {
        t(language, "GitHub account", "GitHub 账号")
    } else if service.auth == ServiceAuth::ApiKey {
        key_static = t(language, "API key", "API 密钥").to_owned();
        key_static.as_str()
    } else {
        t(language, "Key", "密钥")
    };
    let key_desc = if matches!(service.id, "vertex" | "vertex-claude") {
        t(
            language,
            "Uses Application Default Credentials or the gcloud CLI; no key is needed.",
            "使用 Application Default Credentials 或 gcloud CLI；无需密钥。",
        )
    } else if service.id == "chatgpt" {
        t(
            language,
            "Sign in with your ChatGPT plan; no API key is needed.",
            "使用你的 ChatGPT 订阅登录；无需 API 密钥。",
        )
    } else if service.id == "copilot" {
        t(
            language,
            "Sign in to use your GitHub Copilot subscription.",
            "登录后即可使用你的 GitHub Copilot 订阅。",
        )
    } else if service.auth == ServiceAuth::ApiKey {
        t(
            language,
            "Paste the key from your account with this service.",
            "粘贴你在此服务账号下的密钥。",
        )
    } else {
        t(language, "Not needed for this service.", "此服务不需要密钥。")
    };
    let mut specs: Vec<RowSpec> = Vec::new();
    let provider_id_row = (service.id == "custom" && !minimal).then(|| {
        specs.push(RowSpec {
            title: t(language, "Provider ID", "Provider ID"),
            desc: Some(if form.editing {
                t(
                    language,
                    "The connection key and the provider half of model references. It cannot be changed after saving.",
                    "此连接的键，也是模型引用中的 Provider 部分；保存后不可更改。",
                )
            } else {
                t(
                    language,
                    "Your name for this provider in model references, such as ID/model. It cannot be changed after saving.",
                    "你在模型引用中使用的 Provider 名称，例如 ID/model；保存后不可更改。",
                )
            }),
            control: control_size(280.0),
            extra_height: 0.0,
        });
        specs.len() - 1
    });
    let name_row = (!minimal || has_sibling_profile(app, service, connection_id)).then(|| {
        specs.push(RowSpec {
            title: t(language, "Name", "名称"),
            desc: Some(t(
                language,
                "What this connection is called in pickers; optional.",
                "此连接在选择器中显示的名字；可选。",
            )),
            control: control_size(280.0),
            extra_height: 0.0,
        });
        specs.len() - 1
    });
    let icon_row = name_row.map(|_| {
        specs.push(RowSpec {
            title: t(language, "Connection icon", "连接图标"),
            desc: Some(t(
                language,
                "One or two characters and a color. Clear both for automatic.",
                "一至两个字符及底色。全部留空则自动选择。",
            )),
            control: control_size(280.0),
            extra_height: 0.0,
        });
        specs.len() - 1
    });
    specs.push(RowSpec {
        title: key_title,
        desc: Some(key_desc),
        control: control_size(
            if service.auth == ServiceAuth::ApiKey
                || (matches!(service.id, "chatgpt" | "vertex" | "vertex-claude") && service.supported)
            {
                280.0
            } else if service.id == "copilot" && service.supported {
                COPILOT_CONTROL_WIDTH
            } else {
                0.0
            },
        ),
        extra_height: 0.0,
    });
    let key_row = specs.len() - 1;
    if service.id == "copilot" && service.supported {
        // The device code panel sits under the sign-in button and grows to an error line; the
        // full panel height is reserved in every state so the rows below never move.
        specs[key_row].extra_height = COPILOT_PANEL_EXTRA;
    }
    let address_row = (!oauth).then(|| {
        specs.push(RowSpec {
            title: t(language, "Address", "地址"),
            desc: Some(base_desc),
            control: control_size(280.0),
            extra_height: 0.0,
        });
        specs.len() - 1
    });
    let model_row = (!minimal).then(|| {
        specs.push(RowSpec {
            title: model_title,
            desc: Some(model_desc),
            control: control_size(280.0),
            extra_height: 0.0,
        });
        specs.len() - 1
    });
    let effort_row = (!minimal).then(|| {
        specs.push(RowSpec {
            title: t(language, "Default effort", "默认推理档位"),
            desc: Some(t(
                language,
                "New conversations on this connection start here; optional.",
                "此连接上的新对话默认使用该档位；可选。",
            )),
            control: control_size(280.0),
            extra_height: 0.0,
        });
        specs.len() - 1
    });
    let mut style_row = None;
    if !minimal && service.id == "custom" {
        style_row = Some(specs.len());
        specs.push(RowSpec {
            title: t(language, "API style", "API 类型"),
            desc: Some(t(
                language,
                "The shape of requests this endpoint expects.",
                "此端点期望的请求格式。",
            )),
            control: control_size(style_width),
            extra_height: 0.0,
        });
    }
    let websocket_row = (!minimal && state.style_draft == ApiStyle::Responses).then(|| {
        specs.push(RowSpec {
            title: "WebSockets",
            desc: Some(t(language,
                "Reuse a connection across tool calls. Turn on only for endpoints that support Responses over WebSockets.",
                "在多次工具调用间复用连接。仅在端点支持 Responses WebSockets 时开启。")),
            control: control_size(40.0),
            extra_height: 0.0,
        });
        specs.len() - 1
    });
    let anthropic = !minimal && shows_cache_keepalive(state.style_draft);
    let cache_interval_row = anthropic.then(|| {
        specs.push(RowSpec {
            title: t(language, "Cache keep-alive", "缓存保活间隔"),
            desc: Some(t(
                language,
                "Seconds after a request begins at which a running command refreshes the prompt cache; 0 turns it off; empty uses the global value.",
                "请求开始多少秒后为运行中的命令刷新提示缓存；0 关闭，留空使用全局值。",
            )),
            control: control_size(128.0),
            extra_height: 0.0,
        });
        specs.len() - 1
    });
    let cache_max_row = anthropic.then(|| {
        specs.push(RowSpec {
            title: t(language, "Cache refresh cap", "缓存刷新上限"),
            desc: Some(t(
                language,
                "Most refreshes during one command; empty uses the default limit.",
                "单条命令最多刷新次数；留空时使用默认上限。",
            )),
            control: control_size(128.0),
            extra_height: 0.0,
        });
        specs.len() - 1
    });
    let extra_row = (!minimal).then(|| {
        specs.push(RowSpec {
            title: t(language, "Extra request fields", "额外请求字段"),
            desc: Some(t(
                language,
                "One JSON object merged into every request; optional.",
                "一个 JSON 对象，会合并进每个请求；可选。",
            )),
            control: control_size(280.0),
            extra_height: 0.0,
        });
        specs.len() - 1
    });
    let controls = dynamic_rows(ui, width, &specs, palette);
    if let Some(row) = name_row {
        text_input_at(
            ui,
            controls[row],
            Id::unique("settings-connection-name"),
            &mut state.label_draft,
            &format!("e.g. {} work", service.name),
            false,
            palette,
        );
    }
    if let Some(row) = icon_row {
        let area = controls[row];
        let icon_width = 54.0_f32.min(area.width() * 0.32);
        let mut field = area;
        field.set_width(icon_width);
        text_input_at(
            ui,
            field,
            Id::unique("connection-icon"),
            &mut state.icon_draft,
            "Aa",
            false,
            palette,
        );
        field.set_left(field.right() + 8.0);
        field.set_right((field.left() + 96.0).min(area.right()));
        text_input_at(
            ui,
            field,
            Id::unique("connection-color"),
            &mut state.color_draft,
            "#RRGGBB",
            false,
            palette,
        );
        for (index, &value) in PROFILE_COLORS.iter().enumerate() {
            let x = field.right() + 8.0 + index as f32 * 20.0;
            if x + 20.0 > area.right() {
                break;
            }
            let rect = Rect::from_center_size(Pos2::new(x + 10.0, area.center().y), Vec2::splat(20.0));
            let id = Id::unique(("connection-color", index));
            let response = ui
                .interact(rect, id, Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            let on = state.color_draft.trim().eq_ignore_ascii_case(value);
            let hover = motion::hover(ui.ctx(), id, response.hovered() || on);
            ui.painter()
                .circle_filled(rect.center(), 6.0 + hover, profile_color(value).unwrap_or(palette.fill));
            if on {
                ui.painter()
                    .circle_stroke(rect.center(), 9.0, Stroke::new(1.0, palette.muted));
            }
            if response.clicked() {
                state.color_draft = if on { String::new() } else { value.into() };
            }
        }
    }
    if let Some(row) = provider_id_row {
        let rect = controls[row];
        if form.editing {
            read_only_text_at(
                ui,
                rect,
                Id::unique("settings-provider-id"),
                &state.provider_id_draft,
                palette,
            );
        } else if text_input_at(
            ui,
            rect,
            Id::unique("settings-provider-id"),
            &mut state.provider_id_draft,
            "e.g. my-provider",
            false,
            palette,
        )
        .changed()
        {
            state.provider_id_touched = true;
            state.model_discovery.discard();
        }
    }
    if service.auth == ServiceAuth::ApiKey {
        if text_input_at(
            ui,
            controls[key_row],
            Id::unique("settings-key"),
            &mut state.key_draft,
            if service.key_optional() {
                t(app.cfg.language, "Optional", "可选")
            } else {
                "Paste your API key"
            },
            true,
            palette,
        )
        .changed()
        {
            state.model_discovery.discard();
        }
    } else if service.id == "copilot" {
        // The button sits on the row's shared axis; the device code panel hangs below it in the
        // height the row reserves, so the label and its primary control never separate.
        draw_copilot_sign_in(app, ui, state, controls[key_row], connection_id, language, palette);
    } else if service.id == "chatgpt" {
        draw_chatgpt_sign_in(app, ui, state, controls[key_row], connection_id, language, palette);
    } else if matches!(service.id, "vertex" | "vertex-claude") {
        draw_vertex_sign_in(app, ui, state, controls[key_row], connection_id, language, palette);
    }
    if let Some(row) = address_row {
        text_input_at(
            ui,
            controls[row],
            Id::unique("settings-base"),
            &mut state.base_draft,
            &base_hint,
            false,
            palette,
        );
    }
    if let Some(row) = model_row {
        text_input_at(
            ui,
            controls[row],
            Id::unique("settings-model"),
            &mut state.model_draft,
            &model_hint,
            false,
            palette,
        );
    }
    if let Some(effort_row) = effort_row {
        text_input_at(
            ui,
            controls[effort_row],
            Id::unique("settings-connection-effort"),
            &mut state.effort_draft,
            "none, minimal, low, medium, high, xhigh, max, ultra or persistent",
            false,
            palette,
        );
    }
    if service.id == "custom"
        && let Some(row) = style_row
    {
        let selected = match state.style_draft {
            ApiStyle::Chat => 0,
            ApiStyle::Responses => 1,
            ApiStyle::Anthropic => 2,
        };
        if let Some(index) = seg_at(
            app,
            ui,
            controls[row],
            SegControl {
                options: &style_options,
                selected,
                metrics: SegMetrics::settings(),
                id: "settings-api-style",
            },
            palette,
        ) {
            state.style_draft = [ApiStyle::Chat, ApiStyle::Responses, ApiStyle::Anthropic][index];
        }
    }
    if let Some(row) = websocket_row
        && toggle_at(
            ui,
            controls[row],
            state.websockets_draft,
            Id::unique("settings-websockets"),
            palette,
        )
    {
        state.websockets_draft = !state.websockets_draft;
    }
    if let Some(row) = cache_interval_row {
        text_input_at(
            ui,
            controls[row],
            Id::unique("settings-cache-keepalive"),
            &mut state.cache_keepalive_s_draft,
            "240",
            false,
            palette,
        );
    }
    if let Some(row) = cache_max_row {
        text_input_at(
            ui,
            controls[row],
            Id::unique("settings-cache-keepalive-max"),
            &mut state.cache_keepalive_max_draft,
            "Auto",
            false,
            palette,
        );
    }
    if let Some(extra_row) = extra_row {
        text_input_at(
            ui,
            controls[extra_row],
            Id::unique("settings-connection-extra"),
            &mut state.extra_draft,
            "e.g. {\"temperature\": 0.3}",
            false,
            palette,
        );
    }

    // Process edits before polling: a result already queued on this very frame belongs to
    // the previous endpoint. An open model editor owns its row until Save or Cancel.
    sync_discovery_target(state, service);
    if state.model_editor.is_none()
        && let Some(result) = state.model_discovery.poll()
    {
        if service.id == "chatgpt" {
            app.refresh_connection(connection_id);
        }
        match result {
            Ok(models) => {
                let changes = merge_discovered_models(service, &mut state.saved_models, &models);
                let selected = select_first_default(service, &mut state.model_draft, &models);
                let count = models.len();
                let model_discovery::Merge { added, updated } = changes;
                let mut message = match language {
                    Language::English => format!("Found {count} models. Added {added}, updated {updated}."),
                    Language::Chinese => format!("发现 {count} 个模型，新增 {added} 个，更新 {updated} 个。"),
                };
                if selected {
                    message.push_str(t(language, " Selected the first model.", "已选中第一个模型。"));
                }
                if selected || added > 0 || updated > 0 {
                    message.push_str(t(language, " Save the connection to keep changes.", "保存连接后生效。"));
                }
                state.model_discovery.set_note(DiscoveryNoteTone::Ok, message);
            }
            Err(message) => state.model_discovery.set_note(DiscoveryNoteTone::Error, message),
        }
        ui.ctx().request_repaint();
    }
    if can_fetch && let Some((note, tone)) = state.model_discovery.note() {
        ui.add_space(18.0);
        let color = match tone {
            DiscoveryNoteTone::Info => palette.muted,
            DiscoveryNoteTone::Ok => palette.ok,
            DiscoveryNoteTone::Error => palette.amber,
        };
        let note = layout_text(
            ui.ctx(),
            note,
            FontId::new(12.5, fonts::regular()),
            color,
            width,
            Some(12.5 * 1.55),
        );
        let (row, _) = ui.allocate_exact_size(Vec2::new(width, note.size().y), Sense::hover());
        ui.painter().galley(row.min, note, Color32::PLACEHOLDER);
    }

    if service.id == "custom"
        && !form.editing
        && state.provider_id_touched
        && let Some(error) = custom_provider_id_error(&state.provider_id_draft, |candidate| {
            custom_provider_id_occupied(app, candidate)
        })
    {
        ui.add_space(10.0);
        let note = layout_text(
            ui.ctx(),
            &error,
            FontId::new(12.5, fonts::regular()),
            palette.amber,
            width,
            Some(12.5 * 1.55),
        );
        let (row, _) = ui.allocate_exact_size(Vec2::new(width, note.size().y), Sense::hover());
        ui.painter().galley(row.min, note, Color32::PLACEHOLDER);
    }

    draw_saved_models_section(app, ui, state, service, width, palette);
    ui.add_space(FOOTER_GAP);
    let save_label = t(language, "Save", "保存");
    let save_w = button_width(ui, save_label, None);
    let remove_label = if state.confirm_remove {
        t(language, "Confirm remove", "确认移除")
    } else {
        t(language, "Remove", "移除")
    };
    let remove_w = if form.editing && has_saved {
        button_width(ui, remove_label, None)
    } else {
        0.0
    };
    let make_label = t(language, "Make default", "设为默认");
    let make_w = if form.editing {
        button_width(ui, make_label, None)
    } else {
        0.0
    };
    let row = Rect::from_min_size(ui.cursor().min, Vec2::new(width, CONTROL_HEIGHT));
    let [remove_rect, make_rect, save_rect] = connection_actions(row, remove_w, make_w, save_w);
    let remove = remove_w > 0.0
        && button_at(
            ui,
            remove_rect,
            remove_label,
            ButtonKind::Danger,
            Id::unique("settings-remove"),
            palette,
        );
    let make = make_w > 0.0
        && button_at(
            ui,
            make_rect,
            make_label,
            ButtonKind::Secondary,
            Id::unique("settings-make-default"),
            palette,
        );
    let save = button_at(
        ui,
        save_rect,
        save_label,
        ButtonKind::Primary,
        Id::unique("settings-save-connection"),
        palette,
    );
    ui.allocate_space(row.union(make_rect).size());
    if cancel {
        leave_form_to_list(state);
    } else if remove {
        if state.confirm_remove {
            remove_connection(app, state, connection_id);
        } else {
            state.confirm_remove = true;
        }
    } else if make {
        make_default(app, state, service, connection_id);
    } else if save {
        save_connection(app, state, form);
    }
    if let Some(status) = &state.status {
        ui.add_space(14.0);
        let status = layout_text(
            ui.ctx(),
            status,
            FontId::new(13.0, fonts::regular()),
            palette.amber,
            width,
            Some(13.0 * 1.55),
        );
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, status.size().y), Sense::hover());
        ui.painter().galley(rect.min, status, Color32::PLACEHOLDER);
    }
}

/// The Copilot row's control: start the GitHub sign-in, cancel it, or sign out. While the device
/// flow is pending, or when it failed, the code and its actions stay visible under the button
/// instead of living only in a fading toast.
fn draw_copilot_sign_in(
    app: &mut App,
    ui: &mut Ui,
    state: &mut SettingsState,
    rect: Rect,
    connection_id: &str,
    language: Language,
    palette: Palette,
) {
    let control = rect;
    if let Some(flow) = state.copilot.take() {
        let Some(result) = flow.poll(&mut state.copilot_code, |url| app.open_browser(ui.ctx(), url)) else {
            if button_at(
                ui,
                control,
                t(language, "Cancel sign-in", "取消登录"),
                ButtonKind::Quiet,
                Id::unique("settings-copilot-cancel"),
                palette,
            ) {
                state.copilot_code = None;
            } else {
                state.copilot = Some(flow);
            }
            draw_copilot_device_code(app, ui, state, control, language, palette);
            return;
        };
        ui.ctx().request_repaint();
        match accept_sign_in(&flow.connection, connection_id, result) {
            Ok(()) => {
                signed_in_models(app, ui.ctx(), state, connection_id);
                state.copilot_code = None;
                state.copilot_error = None;
                state.status =
                    Some(t(language, "Signed in with GitHub Copilot.", "已登录 GitHub Copilot。").to_owned());
                app.notify(
                    t(language, "GitHub Copilot signed in", "GitHub Copilot 已登录"),
                    4.0,
                    Some(ToastMark::Success),
                );
            }
            Err(error) => {
                state.copilot_error = Some(format!(
                    "{} {error}",
                    t(language, "Copilot sign-in failed:", "Copilot 登录失败："),
                ));
            }
        }
        draw_copilot_device_code(app, ui, state, control, language, palette);
        return;
    }
    if state.is_signed_in(app, connection_id) {
        state.copilot_error = None;
        state.copilot_code = None;
        let label = t(language, "Sign out", "退出登录");
        if button_at(
            ui,
            control,
            label,
            ButtonKind::Quiet,
            Id::unique("settings-copilot-sign-out"),
            palette,
        ) {
            state.sign_out(
                app,
                connection_id,
                t(language, "Signed out of GitHub Copilot.", "已退出 GitHub Copilot。"),
            );
        }
        draw_copilot_device_code(app, ui, state, control, language, palette);
        return;
    }
    if button_at(
        ui,
        control,
        t(language, "Sign in with GitHub", "使用 GitHub 登录"),
        ButtonKind::Secondary,
        Id::unique("settings-copilot-sign-in"),
        palette,
    ) {
        match CopilotFlow::start(ui.ctx(), connection_id.to_owned()) {
            Some(flow) => {
                state.copilot = Some(flow);
                state.copilot_code = None;
                state.copilot_error = None;
                state.status = Some(
                    t(
                        language,
                        "Waiting for a device code from GitHub…",
                        "正在等待 GitHub 的设备码…",
                    )
                    .to_owned(),
                );
            }
            None => {
                state.copilot_error = Some(t(language, "The sign-in could not start.", "无法启动登录。").to_owned());
            }
        }
    }
    draw_copilot_device_code(app, ui, state, control, language, palette);
}

/// The device code panel under the Copilot sign-in: the code in a quiet field with Copy and
/// Open GitHub buttons, and the failure message in the danger colour. The code stays visible
/// after the flow ends until the sign-in is cancelled or restarted. It rides `appear` on an id
/// that carries the code itself, so a fresh code fades in on the shared swift curve.
fn draw_copilot_device_code(
    app: &mut App,
    ui: &mut Ui,
    state: &mut SettingsState,
    rect: Rect,
    language: Language,
    palette: Palette,
) {
    let has_code = state.copilot_code.is_some();
    if !has_code && state.copilot_error.is_none() {
        return;
    }
    let appear = motion::appear(
        ui.ctx(),
        ui.scope_id().with((
            "settings-copilot-code",
            state.copilot_code.as_ref().map(|code| code.user_code.as_str()),
        )),
    );
    if motion::enabled(ui.ctx()) && appear < 1.0 {
        ui.ctx().request_repaint();
    }
    ui.scope(|ui| {
        ui.multiply_opacity(appear);
        let x = rect.left();
        let mut y = rect.bottom() + COPILOT_PANEL_GAP;
        if let Some(code) = &state.copilot_code {
            let code_rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(COPILOT_CODE_WIDTH, COPILOT_CODE_HEIGHT));
            let painter = ui.painter().clone();
            painter.rect_filled(code_rect, 9.0, palette.fill);
            painter.rect_stroke(code_rect, 9.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            let font = FontId::new(22.0, fonts::named(fonts::MONO));
            let _ = crate::gui::selectable::galley(
                ui,
                code_rect.shrink2(Vec2::new(10.0, 6.0)),
                widgets::truncated_line(
                    ui.ctx(),
                    &code.user_code,
                    font,
                    palette.ink,
                    (COPILOT_CODE_WIDTH - 20.0).max(20.0),
                ),
            );
            y += COPILOT_CODE_HEIGHT + COPILOT_BUTTON_GAP;
            let copy_label = t(language, "Copy", "复制");
            let open_label = t(language, "Open GitHub", "打开 GitHub");
            let copy_w = button_width(ui, copy_label, Some("copy"));
            let open_w = button_width(ui, open_label, Some("external"));
            if action_button_at(
                app,
                ui,
                Rect::from_min_size(Pos2::new(x, y), Vec2::new(copy_w, CONTROL_HEIGHT)),
                (copy_label, Some("copy"), Id::unique("settings-copilot-copy")),
                ButtonKind::Secondary,
                palette,
            ) {
                ui.ctx().copy_text(code.user_code.clone());
                app.notify_l("Code copied", "代码已复制", 2.0, None);
            }
            if action_button_at(
                app,
                ui,
                Rect::from_min_size(Pos2::new(x + copy_w + 8.0, y), Vec2::new(open_w, CONTROL_HEIGHT)),
                (open_label, Some("external"), Id::unique("settings-copilot-open-github")),
                ButtonKind::Secondary,
                palette,
            ) {
                app.open_browser(ui.ctx(), code.verification_uri.clone());
            }
            y += CONTROL_HEIGHT + COPILOT_ERROR_GAP;
        }
        if let Some(error) = state.copilot_error.clone() {
            let galley = layout_text(
                ui.ctx(),
                &error,
                FontId::new(13.0, fonts::regular()),
                palette.red,
                (COPILOT_CONTROL_WIDTH - 4.0).max(20.0),
                Some(COPILOT_ERROR_LINE),
            );
            ui.painter().galley(Pos2::new(x, y), galley, Color32::PLACEHOLDER);
        }
    });
}

/// The ChatGPT row's control: open the browser sign-in, cancel it, or sign out.
fn draw_chatgpt_sign_in(
    app: &mut App,
    ui: &mut Ui,
    state: &mut SettingsState,
    rect: Rect,
    connection_id: &str,
    language: Language,
    palette: Palette,
) {
    if let Some(flow) = state.chatgpt.take() {
        let Some(result) = flow.poll() else {
            if !button_at(
                ui,
                rect,
                t(language, "Cancel sign-in", "取消登录"),
                ButtonKind::Quiet,
                Id::unique("settings-chatgpt-cancel"),
                palette,
            ) {
                state.chatgpt = Some(flow);
            }
            return;
        };
        ui.ctx().request_repaint();
        match accept_sign_in(&flow.connection, connection_id, result) {
            Ok(()) => {
                signed_in_models(app, ui.ctx(), state, connection_id);
                state.status = Some(t(language, "Signed in with ChatGPT.", "已登录 ChatGPT。").to_owned());
                app.notify(
                    t(language, "ChatGPT signed in", "ChatGPT 已登录"),
                    4.0,
                    Some(ToastMark::Success),
                );
            }
            Err(error) => {
                state.status = Some(format!(
                    "{} {error}",
                    t(language, "ChatGPT sign-in failed:", "ChatGPT 登录失败："),
                ));
            }
        }
        return;
    }
    if state.is_signed_in(app, connection_id) {
        if button_at(
            ui,
            rect,
            t(language, "Sign out", "退出登录"),
            ButtonKind::Quiet,
            Id::unique("settings-chatgpt-sign-out"),
            palette,
        ) {
            state.sign_out(
                app,
                connection_id,
                t(language, "Signed out of ChatGPT.", "已退出 ChatGPT。"),
            );
        }
        return;
    }
    if button_at(
        ui,
        rect,
        t(language, "Sign in with ChatGPT", "使用 ChatGPT 登录"),
        ButtonKind::Secondary,
        Id::unique("settings-chatgpt-sign-in"),
        palette,
    ) {
        match SignIn::chatgpt(ui.ctx(), connection_id.to_owned()) {
            Some(flow) => {
                state.chatgpt = Some(flow);
                state.status = Some(
                    t(
                        language,
                        "Waiting for the browser to return the sign-in…",
                        "正在等待浏览器返回登录结果…",
                    )
                    .to_owned(),
                );
            }
            None => {
                state.status = Some(t(language, "The sign-in could not start.", "无法启动登录。").to_owned());
            }
        }
    }
}

/// The Vertex row's control: check Google Cloud credentials or forget the stored token.
fn draw_vertex_sign_in(
    app: &mut App,
    ui: &mut Ui,
    state: &mut SettingsState,
    rect: Rect,
    connection_id: &str,
    language: Language,
    palette: Palette,
) {
    if let Some(flow) = state.vertex.take() {
        let Some(result) = flow.poll() else {
            let _ = button_at(
                ui,
                rect,
                t(language, "Checking…", "正在检查…"),
                ButtonKind::Quiet,
                Id::unique("settings-vertex-checking"),
                palette,
            );
            state.vertex = Some(flow);
            return;
        };
        ui.ctx().request_repaint();
        match accept_sign_in(&flow.connection, connection_id, result) {
            Ok(()) => {
                app.refresh_connection(connection_id);
                state.remember_unsaved_sign_in(app, connection_id);
                state.status = Some(
                    t(
                        language,
                        "Google Cloud credentials found.",
                        "已找到 Google Cloud 凭据。",
                    )
                    .to_owned(),
                );
                app.notify(
                    t(language, "Google Cloud sign-in found", "已找到 Google Cloud 登录"),
                    4.0,
                    Some(ToastMark::Success),
                );
            }
            Err(error) => {
                state.status = Some(format!(
                    "{} {error}",
                    t(language, "Google Cloud check failed:", "Google Cloud 检查失败："),
                ));
            }
        }
        return;
    }
    if state.is_signed_in(app, connection_id) {
        if button_at(
            ui,
            rect,
            t(language, "Forget token", "忘记令牌"),
            ButtonKind::Quiet,
            Id::unique("settings-vertex-sign-out"),
            palette,
        ) {
            state.sign_out(
                app,
                connection_id,
                t(language, "Stored Google token removed.", "已移除保存的 Google 令牌。"),
            );
        }
        return;
    }
    if button_at(
        ui,
        rect,
        t(language, "Check Google Cloud sign-in", "检查 Google Cloud 登录"),
        ButtonKind::Secondary,
        Id::unique("settings-vertex-sign-in"),
        palette,
    ) {
        match SignIn::vertex(ui.ctx(), connection_id.to_owned()) {
            Some(flow) => {
                state.vertex = Some(flow);
                state.status = Some(
                    t(
                        language,
                        "Looking for Application Default Credentials or gcloud…",
                        "正在查找 Application Default Credentials 或 gcloud…",
                    )
                    .to_owned(),
                );
            }
            None => {
                state.status = Some(t(language, "The check could not start.", "无法启动检查。").to_owned());
            }
        }
    }
}

enum DiscoveryRequest {
    /// An API-key or keyless endpoint listed through its `/models`.
    Endpoint(DiscoveryTarget),
    /// Copilot's list is behind the GitHub-to-Copilot token exchange and its account endpoint.
    Copilot {
        target: DiscoveryTarget,
        github_token: String,
    },
    /// The ChatGPT plan catalog is read with the stored account token.
    ChatGptPlan { connection_id: String, stored: String },
}

fn signed_in_models(app: &mut App, ctx: &Context, state: &mut SettingsState, connection_id: &str) {
    app.refresh_connection(connection_id);
    // Keep the form's normalized target. Resetting it here would immediately cancel the
    // just-started fetch on the next frame, even if its answer was already waiting.
    state.model_discovery.discard();
    state.remember_unsaved_sign_in(app, connection_id);
    if state.saved_models.is_empty()
        && let Some(service) = state.connection_form.as_ref().map(|form| form.service)
        && model_discovery::supports(service)
        && let Ok(request) = discovery_target(app, service, state, connection_id)
    {
        state.model_discovery.start(ctx, request);
    }
}

fn check_model_base(base: &str, language: Language) -> Result<(), String> {
    use barehand_http::winhttp::{ModelBaseError, validate_model_base};
    validate_model_base(base).map_err(|error| {
        match error {
            ModelBaseError::Invalid => t(
                language,
                "Use an HTTP(S) address without credentials, query parameters or fragments.",
                "请输入不含凭据、查询参数或片段的 HTTP(S) 地址。",
            ),
            ModelBaseError::RequiresHttps => t(
                language,
                "Use HTTPS for a server outside your local network.",
                "访问本地网络以外的服务器时请使用 HTTPS。",
            ),
        }
        .to_owned()
    })
}

fn discovery_target(
    app: &App,
    service: &ServiceDef,
    state: &SettingsState,
    connection_id: &str,
) -> Result<DiscoveryRequest, String> {
    if service.id == "chatgpt" {
        let stored = app
            .connections
            .iter()
            .find(|connection| connection.id == connection_id)
            .and_then(|connection| connection.api_key.clone())
            .or_else(|| stored_secret(connection_id))
            .ok_or("Sign in with ChatGPT before fetching models.")?;
        return Ok(DiscoveryRequest::ChatGptPlan {
            connection_id: connection_id.to_owned(),
            stored,
        });
    }
    let draft = state.base_draft.trim();
    let base = if draft.is_empty() {
        service.default_base.trim()
    } else {
        draft
    };
    if base.is_empty() {
        return Err("Enter the service's API address before fetching models.".to_owned());
    }
    if !auth_owns_base(service) {
        check_model_base(base, app.cfg.language)?;
    }
    let style = if service.id == "custom" {
        state.style_draft
    } else {
        app.cfg
            .connections
            .get(connection_id)
            .and_then(|config| config.api_style)
            .unwrap_or(service.api_style)
    };
    let api_key = if service.auth == ServiceAuth::ApiKey {
        let typed = state.key_draft.trim();
        if !typed.is_empty() {
            if !valid_api_key(typed) {
                return Err(invalid_api_key_message(service, app.cfg.connections.get(connection_id)));
            }
            Some(typed.to_owned())
        } else {
            let connection = app.connections.iter().find(|c| c.id == connection_id);
            if let Some(error) = connection.and_then(|c| c.key_error.as_ref()) {
                return Err(error.clone());
            }
            connection.and_then(|c| c.api_key.clone())
        }
    } else {
        None
    };
    if service.auth == ServiceAuth::ApiKey && !service.key_optional() && api_key.is_none() {
        return Err("Enter an API key before fetching models.".to_owned());
    }
    let target = DiscoveryTarget {
        style,
        base_url: base.to_owned(),
        api_key,
        extra_headers: Vec::new(),
    };
    if service.id == "copilot" {
        let github_token = app
            .connections
            .iter()
            .find(|connection| connection.id == connection_id)
            .and_then(|connection| connection.api_key.clone())
            .or_else(|| stored_secret(connection_id))
            .ok_or("Sign in with GitHub before fetching models.")?;
        return Ok(DiscoveryRequest::Copilot { target, github_token });
    }
    Ok(DiscoveryRequest::Endpoint(target))
}

fn draw_saved_models_section(
    app: &mut App,
    ui: &mut Ui,
    state: &mut SettingsState,
    service: &ServiceDef,
    width: f32,
    palette: Palette,
) {
    let count = state.saved_models.len();
    let language = app.cfg.language;
    let title = if count == 0 {
        t(language, "Saved models", "已保存的模型").to_owned()
    } else {
        format!("{} ({count})", t(language, "Saved models", "已保存的模型"))
    };
    if section_head(
        app,
        ui,
        width,
        &title,
        Some((
            t(language, "Add model", "添加模型"),
            Some("plus"),
            Id::unique("settings-model-add"),
        )),
        SectionLead::BetweenSections,
        palette,
    ) {
        state.model_editor = Some(ModelEditor::new());
    }
    if state.saved_models.is_empty() {
        let note = layout_text(
            ui.ctx(),
            t(
                language,
                "No saved models. Add a model id here, or use Fetch models to discover new ones.",
                "还没有已保存的模型。可以在这里添加模型 id，或使用“获取模型”发现新的模型。",
            ),
            FontId::new(12.5, fonts::regular()),
            palette.muted,
            width,
            Some(12.5 * 1.55),
        );
        let (row, _) = ui.allocate_exact_size(Vec2::new(width, note.size().y), Sense::hover());
        ui.painter().galley(row.min, note, Color32::PLACEHOLDER);
        return;
    }
    let title_font = FontId::new(14.0, fonts::named(fonts::SEMIBOLD));
    let subtitle_font = FontId::new(12.0, fonts::regular());
    let text_width = (width - 44.0 - 8.0 - 62.0).max(0.0);
    let layouts: Vec<(Arc<egui::Galley>, Arc<egui::Galley>)> = state
        .saved_models
        .iter()
        .map(|entry| {
            let title = layout_text(
                ui.ctx(),
                &entry.id,
                title_font.clone(),
                palette.ink,
                text_width,
                Some(19.0),
            );
            let mut details = Vec::new();
            if !entry.label.trim().is_empty() && entry.label.trim() != entry.id {
                details.push(entry.label.trim().to_owned());
            }
            if let Some(context) = entry.context_window {
                details.push(format!(
                    "{} {}",
                    format_context_window(Some(context)),
                    t(language, "context", "上下文")
                ));
            }
            if let Some(output) = entry.max_output {
                details.push(format!(
                    "{} {}",
                    format_context_window(Some(output)),
                    t(language, "output", "输出")
                ));
            }
            if !entry.efforts.is_empty() {
                details.push(format!(
                    "{} {}",
                    t(language, "efforts", "推理档位"),
                    entry.efforts.join("/")
                ));
            }
            let details = if details.is_empty() {
                t(language, "No extra limits", "无额外限制").to_owned()
            } else {
                details.join(" · ")
            };
            let subtitle = layout_text(
                ui.ctx(),
                &details,
                subtitle_font.clone(),
                palette.muted,
                text_width,
                Some(16.5),
            );
            (title, subtitle)
        })
        .collect();
    let heights = layouts
        .iter()
        .map(|(title, subtitle)| saved_model_row_height(title.size().y, subtitle.size().y));
    let rows = allocate_run(ui, width, heights, palette);
    let mut edit = None;
    for (index, (entry, row)) in state.saved_models.iter().zip(rows).enumerate() {
        if ui.is_rect_visible(row) {
            draw_service_mark(
                app,
                ui,
                service.id,
                Some((&entry.id, &entry.label)),
                Rect::from_center_size(Pos2::new(row.left() + 34.0, row.center().y), Vec2::new(28.0, 28.0)),
                false,
                palette,
            );
            let text_x = row.left() + 62.0;
            let (title, subtitle) = &layouts[index];
            let title_height = title.size().y;
            let content_h = title_height + 2.0 + subtitle.size().y;
            let top = row.center().y - content_h * 0.5;
            widgets::paint_galley_text_band_centered(ui.painter(), text_x, top + title_height * 0.5, title.clone());
            widgets::paint_galley_text_band_centered(
                ui.painter(),
                text_x,
                top + title_height + 2.0 + subtitle.size().y * 0.5,
                subtitle.clone(),
            );
        }
        let edit_rect = Rect::from_min_size(
            Pos2::new(row.right() - 44.0, row.center().y - 15.0),
            Vec2::new(30.0, 30.0),
        );
        if widgets::icon_button(
            ui,
            &mut app.icons,
            edit_rect,
            Id::unique(("settings-saved-model-edit", entry.id.as_str())),
            ("pencil", BUTTON_ICON),
            ButtonKind::Quiet,
            palette,
        )
        .on_hover_text(t(language, "Edit saved model", "编辑已保存模型"))
        .clicked()
        {
            edit = Some(index);
        }
    }
    if let Some(index) = edit
        && let Some(entry) = state.saved_models.get(index)
    {
        state.model_editor = Some(ModelEditor::from_entry(index, entry));
    }
}

/// Saved-model rows keep the 64 px baseline for one-line ids and details, and grow with both
/// wrapped blocks so a long id or a narrow sheet cannot paint into the next row.
fn saved_model_row_height(title_h: f32, subtitle_h: f32) -> f32 {
    (title_h + 2.0 + subtitle_h + 26.0).max(64.0)
}

fn draw_model_editor(
    app: &mut App,
    ui: &mut Ui,
    state: &mut SettingsState,
    service: &ServiceDef,
    width: f32,
    max_body: f32,
    palette: Palette,
) -> bool {
    let language = app.cfg.language;
    let editing = state.model_editor.as_ref().is_some_and(|editor| editor.index.is_some());
    let title = if editing {
        t(language, "Edit saved model", "编辑已保存模型")
    } else {
        t(language, "Add saved model", "添加已保存模型")
    };
    // Keep painting the rest of the form on the Cancel click frame: the foreground exit replay
    // captures this frame, so the full panel must still be present for the fade-out.
    let cancel = section_head(
        app,
        ui,
        width,
        title,
        Some((
            t(language, "Cancel", "取消"),
            None,
            Id::unique("settings-model-editor-cancel"),
        )),
        SectionLead::ColumnTop,
        palette,
    );
    let mut remove_clicked = false;
    form_scroll(ui, max_body)
        .id_salt("settings-model-editor-body")
        .show(ui, |ui| {
            let width = ui.available_width();
            let Some(editor) = state.model_editor.as_mut() else {
                return;
            };
            let specs = [
                RowSpec {
                    title: t(language, "Model ID", "模型 ID"),
                    desc: Some(t(language, "The id sent to this service.", "发送给此服务的模型 ID。")),
                    control: control_size(280.0),
                    extra_height: 0.0,
                },
                RowSpec {
                    title: t(language, "Label", "显示名称"),
                    desc: Some(t(
                        language,
                        "The name shown in pickers; optional.",
                        "选择器中显示的名字；可选。",
                    )),
                    control: control_size(280.0),
                    extra_height: 0.0,
                },
                RowSpec {
                    title: t(language, "Context window", "上下文窗口"),
                    desc: Some(t(
                        language,
                        "Tokens the model can hold; required, e.g. 128000 or 128K.",
                        "模型可容纳的 Token 数；必填，例如 128000 或 128K。",
                    )),
                    control: control_size(280.0),
                    extra_height: 0.0,
                },
                RowSpec {
                    title: t(language, "Max output", "最大输出"),
                    desc: Some(t(
                        language,
                        "Most tokens it may write; optional.",
                        "模型最多可写出的 Token 数；可选。",
                    )),
                    control: control_size(280.0),
                    extra_height: 0.0,
                },
                RowSpec {
                    title: t(language, "Reasoning efforts", "推理档位"),
                    desc: Some(t(
                        language,
                        "Comma-separated: none, minimal, low, medium, high, xhigh, max, ultra, persistent.",
                        "逗号分隔：none、minimal、low、medium、high、xhigh、max、ultra、persistent。",
                    )),
                    control: control_size(280.0),
                    extra_height: 0.0,
                },
                RowSpec {
                    title: t(language, "Input type", "输入类型"),
                    desc: Some(t(
                        language,
                        "What the model accepts. Full modality sends audio natively.",
                        "模型可接受的输入。全模态会原生发送音频。",
                    )),
                    control: control_size(320.0),
                    extra_height: 0.0,
                },
                RowSpec {
                    title: t(language, "Delegate Allowed", "允许委派"),
                    desc: Some(t(
                        language,
                        "List in barehand -h and allow barehand -d.",
                        "在 barehand -h 中列出并允许 barehand -d 使用。",
                    )),
                    control: control_size(40.0),
                    extra_height: 0.0,
                },
            ];
            let error_galley = editor.error.as_deref().map(|error| {
                layout_text(
                    ui.ctx(),
                    error,
                    FontId::new(12.5, fonts::regular()),
                    palette.amber,
                    width - FORM_FOOTER_PAD * 2.0,
                    Some(12.5 * 1.55),
                )
            });
            let controls = draw_rows(ui, width, &specs, palette);
            for (rect, (id, value, hint)) in controls[..5].iter().zip([
                ("settings-model-id", &mut editor.id, "model-id"),
                (
                    "settings-model-label",
                    &mut editor.label,
                    t(language, "Optional label", "可选名称"),
                ),
                (
                    "settings-model-context",
                    &mut editor.context_window,
                    t(language, "e.g. 128000 or 128K", "例如 128000 或 128K"),
                ),
                (
                    "settings-model-output",
                    &mut editor.max_output,
                    t(language, "e.g. 16000", "例如 16000"),
                ),
                (
                    "settings-model-efforts",
                    &mut editor.efforts,
                    t(language, "e.g. low, medium, high", "例如 low, medium, high"),
                ),
            ]) {
                text_input_at(ui, *rect, Id::unique(id), value, hint, false, palette);
            }
            let input_options = [
                t(language, "Text", "文本"),
                t(language, "Text+Images", "文本+图片"),
                t(language, "Full modality", "全模态"),
            ]
            .map(text_segment);
            let selected = match editor.input_type {
                InputType::Text => 0,
                InputType::TextImages => 1,
                InputType::Full => 2,
            };
            if let Some(index) = seg_at(
                app,
                ui,
                controls[5],
                SegControl {
                    options: &input_options,
                    selected,
                    metrics: SegMetrics::settings(),
                    id: "settings-model-input-type",
                },
                palette,
            ) {
                editor.input_type = match index {
                    0 => InputType::Text,
                    1 => InputType::TextImages,
                    _ => InputType::Full,
                };
            }
            if toggle_at(
                ui,
                controls[6],
                editor.delegate_allowed,
                Id::unique("settings-model-delegate"),
                palette,
            ) {
                editor.delegate_allowed = !editor.delegate_allowed;
            }
            if let Some(error) = error_galley {
                ui.add_space(8.0);
                let (error_rect, _) = ui.allocate_exact_size(Vec2::new(width, error.size().y), Sense::hover());
                ui.painter().galley(error_rect.min, error, Color32::PLACEHOLDER);
            }
        });
    ui.add_space(FORM_FOOTER_GAP);
    let footer = Rect::from_min_size(ui.cursor().min, Vec2::new(width, CONTROL_HEIGHT));
    let save_label = if editing {
        t(language, "Save model", "保存模型")
    } else {
        t(language, "Add model", "添加模型")
    };
    let remove_label = t(language, "Remove model", "移除模型");
    let remove_w = if editing {
        button_width(ui, remove_label, None)
    } else {
        0.0
    };
    let [remove_rect, save_rect] = footer_actions(footer, remove_w, button_width(ui, save_label, None));
    if editing {
        remove_clicked = button_at(
            ui,
            remove_rect,
            remove_label,
            ButtonKind::Danger,
            Id::unique("settings-model-remove"),
            palette,
        );
    }
    let save_clicked = button_at(
        ui,
        save_rect,
        save_label,
        ButtonKind::Primary,
        Id::unique("settings-model-save"),
        palette,
    );
    ui.add_space(CONTROL_HEIGHT);
    if remove_clicked {
        if let Some(index) = state.model_editor.as_ref().and_then(|editor| editor.index)
            && index < state.saved_models.len()
        {
            state.model_discovery.discard();
            let removed = state.saved_models.remove(index);
            if state.model_draft.trim() == removed.id {
                state.model_draft = state.saved_models.first().map(|m| m.id.clone()).unwrap_or_default();
            }
        }
        state.model_editor = None;
        return true;
    }
    if save_clicked {
        commit_model_editor(state, service);
    }
    cancel
}

fn save_connection(app: &mut App, state: &mut SettingsState, form: &ConnectionForm) {
    let service = form.service;
    let connection_id =
        match save_connection_id(service, form.editing, &state.provider_id_draft, &form.id, |candidate| {
            custom_provider_id_occupied(app, candidate)
        }) {
            Ok(id) => id,
            Err(error) => {
                state.status = Some(error);
                state.provider_id_touched = true;
                return;
            }
        };
    let connection_id = connection_id.as_str();
    if state.model_editor.is_some() {
        state.status = Some("Save or cancel the model you are editing first.".to_owned());
        return;
    }
    if !service.supported {
        state.status = Some("This sign-in is not available in this build.".to_owned());
        return;
    }
    let existing = app.connections.iter().find(|connection| connection.id == connection_id);
    let key = state.key_draft.trim();
    if service.auth == ServiceAuth::ApiKey && !key.is_empty() && !valid_api_key(key) {
        state.status = Some(invalid_api_key_message(service, app.cfg.connections.get(connection_id)));
        return;
    }
    if !service.key_optional()
        && key.is_empty()
        && existing.and_then(|connection| connection.api_key.as_ref()).is_none()
        && stored_secret(connection_id).is_none()
    {
        state.status = Some(
            match service.id {
                "copilot" => "Sign in with GitHub before saving this connection.",
                "chatgpt" => "Sign in with ChatGPT before saving this connection.",
                "vertex" | "vertex-claude" => "Check the Google Cloud sign-in before saving this connection.",
                _ => "Enter an API key.",
            }
            .to_owned(),
        );
        return;
    }
    let base = state.base_draft.trim();
    if base.is_empty() && service.default_base.trim().is_empty() {
        state.status = Some("Enter the service's API address.".to_owned());
        return;
    }
    if !auth_owns_base(service)
        && !base.is_empty()
        && let Err(error) = check_model_base(base, app.cfg.language)
    {
        state.status = Some(error);
        return;
    }
    let model = state.model_draft.trim();
    let has_model = !model.is_empty() || service.default_model.is_some() || !service.models.is_empty();
    if !has_model && !auth_owns_base(service) {
        state.status = Some(
            if matches!(service.id, "azure-openai" | "azure-claude") {
                "Enter the deployment name for this connection."
            } else {
                "Enter a model for this connection."
            }
            .to_owned(),
        );
        return;
    }
    if !model.is_empty() {
        let context_window = state
            .saved_models
            .iter()
            .find(|entry| entry.id == model)
            .and_then(|entry| entry.context_window)
            .or_else(|| {
                service
                    .models
                    .iter()
                    .find(|m| m.id == model)
                    .and_then(|m| m.context_window)
            });
        if context_window.is_none() {
            state.status = Some(
                "This model has no context window. Add it under Saved models with its context window first.".to_owned(),
            );
            return;
        }
    }
    let icon = state.icon_draft.trim();
    let color = state.color_draft.trim();
    if icon.chars().count() > 2
        || icon.chars().any(|c| c.is_whitespace() || c.is_control())
        || (!color.is_empty() && profile_color(color).is_none())
    {
        state.status = Some(
            t(
                app.cfg.language,
                "Use up to two characters and a #RRGGBB color, or leave them blank.",
                "图标限一至两个字符，颜色格式为 #RRGGBB，也可留空。",
            )
            .to_owned(),
        );
        return;
    }
    let clean_label: String = state
        .label_draft
        .trim()
        .chars()
        .filter(|character| !character.is_control())
        .take(200)
        .collect();
    if has_sibling_profile(app, service, connection_id) {
        if clean_label.trim().is_empty() {
            state.status = Some("Enter a name for this profile.".to_owned());
            return;
        }
        if profile_label_taken(app, service, connection_id, &clean_label) {
            state.status = Some(format!(
                "Another {} profile already uses that name; choose a different name.",
                service.name
            ));
            return;
        }
    }
    let default_effort = match parse_single_effort(&state.effort_draft) {
        Ok(effort) => effort,
        Err(message) => {
            state.status = Some(message);
            return;
        }
    };
    let extra_request = match parse_extra_request(&state.extra_draft) {
        Ok(fields) => fields,
        Err(message) => {
            state.status = Some(message);
            return;
        }
    };
    let cache_keepalive_s = match parse_cache_interval(&state.cache_keepalive_s_draft) {
        Ok(value) => value,
        Err(message) => {
            state.status = Some(message);
            return;
        }
    };
    let cache_keepalive_max = match parse_cache_max(&state.cache_keepalive_max_draft) {
        Ok(value) => value,
        Err(message) => {
            state.status = Some(message);
            return;
        }
    };
    if !key.is_empty()
        && let Err(error) = save_api_key(connection_id, key)
    {
        state.status = Some(error);
        return;
    }
    clear_removed_default(&mut app.cfg, connection_id, service, &state.saved_models);
    let config = app.cfg.connections.entry(connection_id.to_owned()).or_default();
    config.service = (connection_id != service.id).then(|| service.id.to_owned());
    config.label = (!clean_label.is_empty()).then_some(clean_label);
    config.icon = (!icon.is_empty()).then(|| icon.to_owned());
    config.color = (!color.is_empty()).then(|| color.to_ascii_uppercase());
    config.api_base = (!base.is_empty() && !auth_owns_base(service)).then(|| base.to_owned());
    config.default_model = (!model.is_empty()).then(|| model.to_owned());
    if service.id == "custom" {
        config.api_style = Some(state.style_draft);
    }
    config.default_effort = default_effort;
    config.supports_websockets = state.style_draft == ApiStyle::Responses && state.websockets_draft;
    config.extra_request = extra_request;
    if shows_cache_keepalive(state.style_draft) {
        config.cache_keepalive_s = cache_keepalive_s;
        config.cache_keepalive_max = cache_keepalive_max;
    } else {
        config.cache_keepalive_s = None;
        config.cache_keepalive_max = None;
    }
    config.models = std::mem::take(&mut state.saved_models);
    app.save_config();
    app.refresh_connection(connection_id);
    if service.auth == ServiceAuth::OAuth {
        app.refresh_auth_models(Some(connection_id));
    }
    leave_form_to_list(state);
    app.notify(
        t(app.cfg.language, "Connection saved", "连接已保存"),
        3.0,
        Some(ToastMark::Success),
    );
}

// Resolution also inserts the global default into the picker. Do not resurrect a removed
// saved model this way, or change a default belonging to a different profile or a builtin.
fn clear_removed_default(
    cfg: &mut barehand_core::config::Config,
    id: &str,
    service: &ServiceDef,
    models: &[ModelEntry],
) {
    if let Some(reference) = cfg.default_model()
        && reference.provider == id
        && cfg
            .connections
            .get(id)
            .is_some_and(|old| old.models.iter().any(|m| m.id == reference.model))
        && !models.iter().any(|m| m.id == reference.model)
        && !service.models.iter().any(|m| m.id == reference.model)
    {
        cfg.default_model = None;
        cfg.default_effort = None;
    }
}

fn merge_discovered_models(
    service: &ServiceDef,
    models: &mut Vec<ModelEntry>,
    discovered: &[ModelEntry],
) -> model_discovery::Merge {
    let fresh = discovered
        .iter()
        .filter(|model| !service.models.iter().any(|builtin| builtin.id == model.id));
    model_discovery::merge_models(models, fresh)
}

fn select_first_default(service: &ServiceDef, model_draft: &mut String, models: &[ModelEntry]) -> bool {
    if service.default_model.is_some()
        || !service.models.is_empty()
        || !model_draft.trim().is_empty()
        || models.is_empty()
    {
        return false;
    }
    *model_draft = models[0].id.clone();
    true
}

fn commit_model_editor(state: &mut SettingsState, service: &ServiceDef) {
    let Some(editor) = state.model_editor.as_mut() else {
        return;
    };
    match apply_model_editor(editor, service, &mut state.saved_models, &mut state.model_draft) {
        Ok(()) => {
            state.model_editor = None;
            state.model_discovery.discard();
        }
        Err(message) => editor.error = Some(message),
    }
}

fn apply_model_editor(
    editor: &ModelEditor,
    service: &ServiceDef,
    saved_models: &mut Vec<ModelEntry>,
    model_draft: &mut String,
) -> Result<(), String> {
    let entry = editor.build(saved_models)?;
    if let Some(index) = editor.index {
        let Some(slot) = saved_models.get_mut(index) else {
            return Err("The saved model is no longer available.".to_owned());
        };
        let renamed_default = model_draft.trim() == editor.original.id.trim() && !editor.original.id.trim().is_empty();
        if renamed_default {
            *model_draft = entry.id.clone();
        }
        *slot = entry;
    } else {
        select_first_default(service, model_draft, std::slice::from_ref(&entry));
        saved_models.push(entry);
    }
    Ok(())
}

fn make_default(app: &mut App, state: &mut SettingsState, service: &ServiceDef, connection_id: &str) {
    let draft = state.model_draft.trim();
    let Some(model) = (!draft.is_empty())
        .then(|| draft.to_owned())
        .or_else(|| service.default_model(app.cfg.connections.get(connection_id)))
    else {
        state.status = Some(
            if matches!(service.id, "azure-openai" | "azure-claude") {
                "Enter a deployment first."
            } else {
                "Enter a model first."
            }
            .to_owned(),
        );
        return;
    };
    let reference = barehand_core::models::ModelRef {
        provider: connection_id.to_owned(),
        model,
    };
    let choice = match crate::connections::resolve_model(&app.connections, &reference) {
        Ok(choice) if choice.known => choice,
        Ok(_) => {
            state.status = Some(
                t(
                    app.cfg.language,
                    "Save the model and connection before making it the default.",
                    "请先保存模型和连接，再设为默认。",
                )
                .to_owned(),
            );
            return;
        }
        Err(error) => {
            state.status = Some(error.to_string());
            return;
        }
    };
    set_default_model(app, &choice);
    let label = choice.model.display_name();
    app.save_config();
    app.refresh_runtime(None);
    state.status = None;
    state.confirm_remove = false;
    app.notify(
        match app.cfg.language {
            Language::Chinese => format!("新对话将使用 {label}"),
            Language::English => format!("New conversations use {label}"),
        },
        3.0,
        Some(ToastMark::Success),
    );
}

fn set_default_model(app: &mut App, choice: &crate::connections::ModelChoice) {
    use barehand_core::models::{efforts_for_model, fit_effort_choice};
    let style = app.connections[choice.connection_index].style;
    let offered = efforts_for_model(style, &choice.model.efforts);
    let current = app.cfg.default_effort.as_deref();
    let preferred = current.or_else(|| (!offered.is_empty()).then_some("high"));
    app.cfg.default_effort = fit_effort_choice(preferred, &offered);
    app.cfg.default_model = Some(choice.reference.to_string());
}

fn remove_connection(app: &mut App, state: &mut SettingsState, connection_id: &str) {
    if let Err(error) = delete_api_key(connection_id) {
        state.confirm_remove = false;
        state.status = Some(error);
        return;
    }
    let was_default = app
        .cfg
        .default_model()
        .is_some_and(|reference| reference.provider == connection_id);
    app.cfg.connections.remove(connection_id);
    if was_default {
        app.cfg.default_model = None;
        app.cfg.default_effort = None;
    }
    app.refresh_connection(connection_id);
    if app.cfg.default_model.is_none()
        && let Some(choice) = first_available_model(&app.connections)
    {
        set_default_model(app, &choice);
    }
    app.save_config();
    leave_form_to_list(state);
    app.notify(t(app.cfg.language, "Connection removed", "连接已移除"), 3.0, None);
}

const KEY_PILL_INSET_Y: f32 = 4.0;

fn key_font() -> FontId {
    FontId::new(12.5, fonts::named(fonts::SEMIBOLD))
}

fn key_text(ui: &Ui, label: &str) -> Arc<egui::Galley> {
    widgets::line(ui.ctx(), label, key_font(), Color32::WHITE)
}

fn key_control(text: &egui::Galley) -> Vec2 {
    control_size((text.size().x + 24.0).max(96.0))
}

fn paint_key(ui: &Ui, pill: Rect, text: Arc<egui::Galley>, color: Color32) {
    let width = (pill.width() - 12.0).max(0.0);
    let text = if text.size().x <= width {
        text
    } else {
        widgets::truncated_line(ui.ctx(), text.text(), key_font(), Color32::WHITE, width)
    };
    let pos = widgets::text_band_centered_top(&text, pill.center().x - text.size().x * 0.5, pill.center().y);
    ui.painter_at(pill).galley_with_override_text_color(pos, text, color);
}

fn draw_shortcuts_page(app: &mut App, ui: &mut Ui, width: f32, palette: Palette) {
    let language = app.cfg.language;
    let mut bindings = KeyBindings::from_config(&app.cfg.shortcuts);
    if let Some(action) = app.shortcut_recording {
        match ui.input_mut(shortcuts::capture) {
            Some(shortcuts::Capture::Cancel) => app.shortcut_recording = None,
            Some(shortcuts::Capture::Invalid) => {
                app.shortcut_recording = None;
                app.notify(shortcuts::INVALID_CHORD, 4.0, None);
            }
            Some(shortcuts::Capture::Chord(chord)) => match bindings.set_checked(action, chord) {
                Ok(()) => {
                    app.cfg.shortcuts = bindings.overrides();
                    app.save_config();
                    app.shortcut_recording = None;
                }
                Err(message) => {
                    app.shortcut_recording = None;
                    app.notify(message, 4.0, None);
                }
            },
            None => {}
        }
    }
    let recording_label = t(language, "Press keys…", "请按下按键…");
    // Every row reserves the wider of its chord and the recording label, so clicking a row to
    // record never resizes its pill or shifts the column.
    let prompt = key_text(ui, recording_label);
    let labels = ShortcutAction::ALL.map(|action| key_text(ui, &bindings.chord(action).label()));
    let specs = std::array::from_fn::<_, { ShortcutAction::ALL.len() }, _>(|index| RowSpec {
        title: ShortcutAction::ALL[index].label(language),
        desc: None,
        control: key_control(&prompt).max(key_control(&labels[index])),
        extra_height: 0.0,
    });
    for ((action, control), label) in ShortcutAction::ALL
        .into_iter()
        .zip(draw_rows(ui, width, &specs, palette))
        .zip(labels)
    {
        let recording = app.shortcut_recording == Some(action);
        let pill = control.shrink2(Vec2::new(0.0, KEY_PILL_INSET_Y));
        let click = ui
            .interact(pill, Id::unique(("shortcut-row", action)), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(t(
                language,
                "Choose, then press the new keys. Esc keeps this one.",
                "选择后按下新的按键；按 Esc 保留当前按键。",
            ));
        let fill = if recording {
            palette.press
        } else if click.hovered() {
            palette.fill_strong
        } else {
            palette.fill
        };
        ui.painter().rect_filled(pill, 999.0, fill);
        if recording {
            ui.painter()
                .rect_stroke(pill, 999.0, Stroke::new(1.0, palette.violet), StrokeKind::Inside);
        }
        let color = if recording {
            palette.violet
        } else if click.hovered() {
            palette.ink
        } else {
            palette.soft
        };
        paint_key(ui, pill, if recording { prompt.clone() } else { label }, color);
        if click.clicked() {
            app.shortcut_recording = if recording { None } else { Some(action) };
        }
    }
    ui.add_space(10.0);
    let restore_label = t(language, "Restore defaults", "恢复默认");
    let restore_w = button_width(ui, restore_label, None);
    let (restore_row, _) = ui.allocate_exact_size(Vec2::new(width, CONTROL_HEIGHT), Sense::hover());
    let restore = Rect::from_min_size(restore_row.min, Vec2::new(restore_w.min(width), CONTROL_HEIGHT));
    if button_at(
        ui,
        restore,
        restore_label,
        ButtonKind::Quiet,
        Id::unique("shortcuts-restore"),
        palette,
    ) {
        app.cfg.shortcuts.clear();
        app.save_config();
        app.shortcut_recording = None;
    }
    section_head(
        app,
        ui,
        width,
        t(language, "Other keys", "其他按键"),
        None,
        SectionLead::BetweenSections,
        palette,
    );
    let entries = [
        (t(language, "Rename this conversation", "重命名当前对话"), "F2"),
        (t(language, "Keys and commands", "按键与命令"), "Ctrl+/"),
        (t(language, "Recall what you sent", "调回已发送的内容"), "↑ ↓"),
        (t(language, "Send a side chat", "发送过问"), "Ctrl+Enter"),
        (
            t(language, "Stop a running side chat", "停止运行中的过问"),
            "Ctrl+Enter, empty",
        ),
        (t(language, "Send or queue a message", "发送或排队消息"), "Enter"),
        (t(language, "New Line", "换行"), "Shift+Enter"),
        (t(language, "Stop a reply", "停止回复"), "Esc"),
        (t(language, "Mention a file", "提及文件"), "@"),
    ];
    let keys = entries.map(|(title, key)| (title, key_text(ui, key)));
    let specs = keys.each_ref().map(|(title, text)| RowSpec {
        title,
        desc: None,
        control: key_control(text),
        extra_height: 0.0,
    });
    for (control, (_, text)) in draw_rows(ui, width, &specs, palette).into_iter().zip(keys) {
        let pill = control.shrink2(Vec2::new(0.0, KEY_PILL_INSET_Y));
        ui.painter().rect_filled(pill, 999.0, palette.fill);
        paint_key(ui, pill, text, palette.soft);
    }
    section_head(
        app,
        ui,
        width,
        t(app.cfg.language, "Slash commands", "斜杠命令"),
        None,
        SectionLead::BetweenSections,
        palette,
    );
    app.refresh_user_commands(ui.ctx());
    let commands: Vec<_> = app
        .user_commands
        .value
        .as_deref()
        .into_iter()
        .flatten()
        .map(|command| {
            let detail = if command.description.trim().is_empty() {
                "sent to the model".to_owned()
            } else {
                format!("{} (sent to the model)", command.description)
            };
            (command.name.as_str(), detail)
        })
        .collect();
    let command_specs: Vec<RowSpec<'_>> = super::slash::COMMANDS
        .iter()
        .map(|info| (info.name, info.detail))
        .chain(commands.iter().map(|(name, detail)| (*name, detail.as_str())))
        .map(|(name, detail)| RowSpec {
            title: name,
            desc: Some(detail),
            control: control_size(0.0),
            extra_height: 0.0,
        })
        .collect();
    dynamic_rows(ui, width, &command_specs, palette);
}

struct ServerCopy<'a> {
    title: &'a str,
    target: &'a str,
    notice: Option<&'a str>,
    error: Option<&'a str>,
}

/// A server's destination stays on one line; interactive sign-in notices and errors must be
/// readable in full. Measure the same galleys we paint, then place the actions beside or below.
fn server_row(ui: &mut Ui, width: f32, copy: ServerCopy<'_>, buttons: &[f32], palette: Palette) -> Vec<Rect> {
    let controls = section_actions_width(buttons);
    let stacked = row_stacked(width, controls);
    let text_w = row_text_width(width, controls);
    let title = layout_text(
        ui.ctx(),
        copy.title,
        FontId::new(13.5, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        text_w,
        Some(20.0),
    );
    let desc_font = FontId::new(12.5, fonts::regular());
    let desc = if let Some(notice) = copy.notice {
        layout_text(ui.ctx(), notice, desc_font, palette.soft, text_w, Some(18.0))
    } else {
        widgets::truncated_line(ui.ctx(), copy.target, desc_font, palette.muted, text_w)
    };
    let error = copy.error.map(|message| {
        layout_text(
            ui.ctx(),
            message,
            FontId::new(12.0, fonts::regular()),
            palette.red,
            (width - 2.0 * ROW_PAD_X).max(0.0),
            Some(17.0),
        )
    });
    let copy_h = title.size().y + 2.0 + desc.size().y.max(18.0);
    let main_h = if stacked {
        copy_h + 10.0 + CONTROL_HEIGHT
    } else {
        copy_h.max(CONTROL_HEIGHT)
    };
    let error_h = error.as_ref().map_or(0.0, |text| 6.0 + text.size().y);
    let height = (main_h + 24.0).max(ROW_MIN) + error_h;
    let (row, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let body = Rect::from_min_max(
        row.min + Vec2::new(ROW_PAD_X, 12.0),
        row.max - Vec2::new(ROW_PAD_X, 12.0 + error_h),
    );
    if ui.is_rect_visible(row) {
        let painter = ui.painter().with_clip_rect(row);
        widgets::card(&painter, row, CARD_RADIUS, set_card(palette), palette.hair);
        let desc_pos = body.min + Vec2::new(0.0, title.size().y + 2.0);
        painter.galley(body.min, title, Color32::PLACEHOLDER);
        if desc.elided {
            let slot = Rect::from_min_size(desc_pos, Vec2::new(text_w, desc.size().y));
            ui.interact(
                slot,
                ui.make_persistent_id(("settings-mcp-target", copy.title)),
                Sense::hover(),
            )
            .on_hover_text(copy.target);
        }
        painter.galley(desc_pos, desc, Color32::PLACEHOLDER);
        if let Some(error) = error {
            painter.galley(body.left_bottom() + Vec2::new(0.0, 6.0), error, Color32::PLACEHOLDER);
        }
    }
    section_action_rects(body, buttons, stacked).collect()
}

fn draw_tools_page(app: &mut App, ui: &mut Ui, state: &mut SettingsState, width: f32, palette: Palette) {
    let language = app.cfg.language;
    let spec = RowSpec {
        title: t(language, "Project instructions", "项目说明"),
        desc: Some(t(
            language,
            "Only a configured project's root AGENTS.md is recognized. The first user message reports agents-md: found, let it be your long-term memory or agents-md: none in cwd, create AGENTS.md as your long-term memory without copying its text. Global agent files, CLAUDE.md, Skills and automatic summaries are not used.",
            "只识别已配置项目根目录的 AGENTS.md。第一条用户消息报告 agents-md: found, let it be your long-term memory 或 agents-md: none in cwd, create AGENTS.md as your long-term memory，但不复制其内容。全局 agent 文件、CLAUDE.md、Skills 和自动摘要都不使用。",
        )),
        control: control_size(0.0),
        extra_height: 0.0,
    };
    draw_rows(ui, width, &[spec], palette);
    let add = Some((
        t(language, "Add server", "添加服务器"),
        Some("plus"),
        Id::unique("settings-add-mcp"),
    ));
    if section_head(
        app,
        ui,
        width,
        t(language, "MCP Servers", "MCP 服务器"),
        add,
        SectionLead::BetweenSections,
        palette,
    ) {
        start_mcp_form(app, state, None);
    }
    let servers = &app.cfg.mcp_servers;
    let remote = |spec: &McpServerConfig| spec.url.as_deref().is_some_and(|url| !url.trim().is_empty());
    if servers.values().any(remote) {
        state.mcp_sign_ins.update(ui.ctx());
    } else {
        state.mcp_sign_ins = McpSignIns::default();
    }
    if !servers.values().any(McpServerConfig::is_usable) {
        empty_card(
            ui,
            width,
            palette,
            t(
                language,
                "No MCP servers. Add one to let the model discover and call its tools.",
                "还没有 MCP 服务器。添加一个后，模型就能发现并调用它的工具。",
            ),
        );
        return;
    }
    let edit_label = t(language, "Edit", "编辑");
    let remove_label = t(language, "Remove", "移除");
    let sign_in_label = t(language, "Sign in", "登录");
    let sign_out_label = t(language, "Sign out", "退出登录");
    let cancel_label = t(language, "Cancel", "取消");
    let edit_w = button_width(ui, edit_label, None);
    let remove_w = button_width(ui, remove_label, None);
    let sign_in_w = button_width(ui, sign_in_label, None)
        .max(button_width(ui, sign_out_label, None))
        .max(button_width(ui, cancel_label, None));
    let all_buttons = [sign_in_w, edit_w, remove_w];
    enum Action {
        Edit,
        Remove,
        Cancel,
        Auth(McpAuthAction),
    }
    let mut action = None;
    for (name, spec) in servers.iter().filter(|(_, spec)| spec.is_usable()) {
        let has_oauth = remote(spec) && !spec.headers.keys().any(|key| key.eq_ignore_ascii_case("authorization"));
        let status = &state.mcp_sign_ins;
        let signed_in = status
            .endpoints
            .as_ref()
            .and_then(|entries| entries.get(name))
            .is_some_and(|saved| Some(saved.as_str()) == spec.url.as_deref().map(str::trim));
        let active = state.mcp_flow.as_ref().filter(|flow| &flow.server == name);
        let can_cancel = active.is_some_and(|flow| flow.action == McpAuthAction::SignIn);
        let buttons = &all_buttons[usize::from(!has_oauth)..];
        let error_line = state
            .mcp_error
            .as_ref()
            .filter(|(server, _)| server == name)
            .map(|(_, message)| message.as_str())
            .or_else(|| {
                (status.failed && remote(spec)).then(|| {
                    t(
                        language,
                        "Cannot read sign-in status. Reopen Tools to retry.",
                        "无法读取登录状态。请重新打开工具页重试。",
                    )
                })
            });
        let hint = active.map(|flow| flow.notice(language));
        let signed_name = (has_oauth && signed_in).then(|| format!("{name} · {}", t(language, "signed in", "已登录")));
        let slots = server_row(
            ui,
            width,
            ServerCopy {
                title: signed_name.as_deref().unwrap_or(name),
                target: &spec.describe().replace('\n', " · "),
                notice: hint.as_deref(),
                error: error_line,
            },
            buttons,
            palette,
        );
        if button_at_enabled(
            ui,
            slots[slots.len() - 2],
            edit_label,
            ButtonKind::Quiet,
            Id::unique(("settings-mcp-edit", name)),
            palette,
            active.is_none(),
        ) {
            action = Some((name.clone(), Action::Edit));
        }
        let can_remove = !remote(spec) || (status.endpoints.is_some() && (!signed_in || state.mcp_flow.is_none()));
        if button_at_enabled(
            ui,
            slots[slots.len() - 1],
            remove_label,
            ButtonKind::Danger,
            Id::unique(("settings-mcp-remove", name)),
            palette,
            active.is_none() && can_remove,
        ) {
            action = Some((
                name.clone(),
                if signed_in {
                    Action::Auth(McpAuthAction::Remove)
                } else {
                    Action::Remove
                },
            ));
        }
        if has_oauth {
            let (label, clicked) = if can_cancel {
                (cancel_label, Action::Cancel)
            } else if signed_in {
                (sign_out_label, Action::Auth(McpAuthAction::SignOut))
            } else {
                (sign_in_label, Action::Auth(McpAuthAction::SignIn))
            };
            if button_at_enabled(
                ui,
                slots[0],
                label,
                ButtonKind::Quiet,
                Id::unique(("settings-mcp-auth", name, signed_in, can_cancel)),
                palette,
                can_cancel || (state.mcp_flow.is_none() && status.endpoints.is_some()),
            ) {
                action = Some((name.clone(), clicked));
            }
        }
        ui.add_space(ROW_GAP);
    }
    let Some((name, action)) = action else { return };
    state.mcp_error = None;
    match action {
        Action::Edit => start_mcp_form(app, state, Some(&name)),
        Action::Remove => {
            app.cfg.mcp_servers.remove(&name);
            app.save_config();
        }
        Action::Cancel => state.mcp_flow = None,
        Action::Auth(action) => match McpOAuthFlow::start(ui.ctx(), name.clone(), servers[&name].clone(), action) {
            Ok(flow) => state.mcp_flow = Some(flow),
            Err(error) => state.mcp_error = Some((name, error.to_string())),
        },
    }
}

fn start_mcp_form(app: &App, state: &mut SettingsState, name: Option<&str>) {
    let form = name
        .and_then(|name| app.cfg.mcp_servers.get(name).map(|spec| (name, spec)))
        .map(|(name, spec)| McpForm {
            original: Some(name.to_owned()),
            name: name.to_owned(),
            command: spec
                .command
                .as_deref()
                .map(|command| format_command_line(command, &spec.args))
                .unwrap_or_default(),
            url: spec.url.clone().unwrap_or_default(),
            env: format_pairs(&spec.env),
            headers: format_pairs(&spec.headers),
            error: None,
        })
        .unwrap_or_default();
    state.mcp_form = Some(form);
}

fn draw_mcp_form(
    app: &mut App,
    ui: &mut Ui,
    state: &mut SettingsState,
    width: f32,
    max_body: f32,
    palette: Palette,
) -> bool {
    let language = app.cfg.language;
    let title = state
        .mcp_form
        .as_ref()
        .and_then(|form| form.original.clone())
        .map(|name| format!("{} {name}", t(language, "Edit", "编辑")))
        .unwrap_or_else(|| t(language, "Add an MCP server", "添加 MCP 服务器").to_owned());
    let cancel = Some((t(language, "Cancel", "取消"), None, Id::unique("settings-mcp-cancel")));
    let cancel_clicked = section_head(app, ui, width, &title, cancel, SectionLead::ColumnTop, palette);
    form_scroll(ui, max_body)
        .id_salt("settings-mcp-form-body")
        .show(ui, |ui| {
            let width = ui.available_width();
            if let Some(form) = state.mcp_form.as_mut() {
                let specs = [
                    RowSpec {
                        title: t(language, "Name", "名称"),
                        desc: Some(t(
                            language,
                            "The name the model uses to call this server.",
                            "模型调用此服务器时使用的名称。",
                        )),
                        control: control_size(280.0),
                        extra_height: 0.0,
                    },
                    RowSpec {
                        title: t(language, "Command line (alternative to URL)", "命令行（与 URL 二选一）"),
                        desc: Some(t(
                            language,
                            "Runs a local stdio server; leave URL empty.",
                            "运行本地 stdio 服务器；此时 URL 留空。",
                        )),
                        control: control_size(280.0),
                        extra_height: 0.0,
                    },
                    RowSpec {
                        title: t(
                            language,
                            "URL (streamable HTTP, alternative to command)",
                            "URL（可流式 HTTP，与命令行二选一）",
                        ),
                        desc: Some(t(
                            language,
                            "A streamable HTTP endpoint; leave command empty.",
                            "可流式 HTTP 端点；此时命令行留空。",
                        )),
                        control: control_size(280.0),
                        extra_height: 0.0,
                    },
                    RowSpec {
                        title: t(
                            language,
                            "Environment (NAME=VALUE, one per line)",
                            "环境变量（每行 NAME=VALUE）",
                        ),
                        desc: Some(t(language, "Passed to the local command.", "传给本地命令的环境变量。")),
                        control: Vec2::new(280.0, 64.0),
                        extra_height: 0.0,
                    },
                    RowSpec {
                        title: t(
                            language,
                            "Headers (NAME=VALUE, one per line)",
                            "请求头（每行 NAME=VALUE）",
                        ),
                        desc: Some(t(language, "Sent with each HTTP request.", "随每次 HTTP 请求发送。")),
                        control: Vec2::new(280.0, 64.0),
                        extra_height: 0.0,
                    },
                ];
                let controls = draw_rows(ui, width, &specs, palette);
                let error_galley = form.error.as_deref().map(|error| {
                    layout_text(
                        ui.ctx(),
                        error,
                        FontId::new(12.5, fonts::regular()),
                        palette.red,
                        width - FORM_FOOTER_PAD * 2.0,
                        Some(12.5 * 1.55),
                    )
                });
                text_input_at(
                    ui,
                    controls[0],
                    Id::unique(("settings-mcp", "name")),
                    &mut form.name,
                    "files",
                    false,
                    palette,
                );
                text_input_at(
                    ui,
                    controls[1],
                    Id::unique(("settings-mcp", "command")),
                    &mut form.command,
                    "npx -y @modelcontextprotocol/server-filesystem C:\\work",
                    false,
                    palette,
                );
                text_input_at(
                    ui,
                    controls[2],
                    Id::unique(("settings-mcp", "url")),
                    &mut form.url,
                    "https://example.com/mcp",
                    false,
                    palette,
                );
                text_area_at(
                    ui,
                    controls[3],
                    Id::unique(("settings-mcp", "env")),
                    &mut form.env,
                    "TOKEN=${MY_TOKEN}",
                    palette,
                );
                text_area_at(
                    ui,
                    controls[4],
                    Id::unique(("settings-mcp", "headers")),
                    &mut form.headers,
                    "Authorization=Bearer ${TOKEN}",
                    palette,
                );
                if let Some(error) = error_galley {
                    ui.add_space(12.0);
                    let (error_rect, _) = ui.allocate_exact_size(Vec2::new(width, error.size().y), Sense::hover());
                    ui.painter().galley(error_rect.min, error, Color32::PLACEHOLDER);
                }
            }
        });
    ui.add_space(FORM_FOOTER_GAP);
    let footer = Rect::from_min_size(ui.cursor().min, Vec2::new(width, CONTROL_HEIGHT));
    let save_label = t(language, "Save", "保存");
    let [_, save_rect] = footer_actions(footer, 0.0, button_width(ui, save_label, None));
    let save = button_at(
        ui,
        save_rect,
        save_label,
        ButtonKind::Primary,
        Id::unique("settings-mcp-save"),
        palette,
    );
    ui.add_space(CONTROL_HEIGHT);
    if save {
        save_mcp_form(app, state);
    }
    cancel_clicked
}

fn save_mcp_form(app: &mut App, state: &mut SettingsState) {
    let Some(form) = state.mcp_form.as_mut() else { return };
    match apply_mcp_form(&mut app.cfg.mcp_servers, form, app.cfg.language) {
        Ok(()) => {
            state.mcp_form = None;
            app.save_config();
        }
        Err(error) => form.error = Some(error),
    }
}

fn apply_mcp_form(
    servers: &mut BTreeMap<String, McpServerConfig>,
    form: &McpForm,
    language: Language,
) -> Result<(), String> {
    let (name, mut spec) = build_mcp_spec(form, language)?;
    if form.original.as_ref() != Some(&name) && servers.contains_key(&name) {
        return Err(t(
            language,
            "That server name is already in use.",
            "该服务器名称已被占用。",
        )
        .to_owned());
    }
    if let Some(original) = &form.original {
        let Some(existing) = servers.remove(original) else {
            return Err(t(language, "That server no longer exists.", "该服务器已不存在。").to_owned());
        };
        // These fields have no editor. Never carry client credentials to a new endpoint.
        if spec.command.is_some() && existing.command.is_some() {
            spec.cwd = existing.cwd;
        }
        if spec.url.is_some() && spec.url.as_deref() == existing.url.as_deref().map(str::trim) {
            spec.oauth = existing.oauth;
        }
    }
    servers.insert(name, spec);
    Ok(())
}

fn build_mcp_spec(form: &McpForm, language: Language) -> Result<(String, McpServerConfig), String> {
    let name = form.name.trim();
    if !is_valid_server_name(name) {
        return Err(t(
            language,
            "A server name is letters, digits, `_`, `.` and `-`.",
            "服务器名称只能包含字母、数字、`_`、`.` 和 `-`。",
        )
        .to_owned());
    }
    let command = form.command.trim();
    let url = form.url.trim();
    if command.is_empty() == url.is_empty() {
        return Err(t(
            language,
            "Give either a command line or a URL.",
            "请提供命令行或 URL 其中一项。",
        )
        .to_owned());
    }
    if !url.is_empty() {
        Ok((
            name.to_owned(),
            McpServerConfig {
                url: Some(url.to_owned()),
                headers: parse_pairs(&form.headers)?,
                ..McpServerConfig::default()
            },
        ))
    } else {
        let (command, args) = parse_command_line(command)?;
        Ok((
            name.to_owned(),
            McpServerConfig {
                command: Some(command),
                args,
                env: parse_pairs(&form.env)?,
                ..McpServerConfig::default()
            },
        ))
    }
}

fn empty_card(ui: &mut Ui, width: f32, palette: Palette, text: &str) {
    let galley = layout_text(
        ui.ctx(),
        text,
        FontId::new(13.5, fonts::regular()),
        palette.muted,
        width - 40.0,
        None,
    );
    // A translated sentence can need more than two lines on a narrow sheet; the empty card
    // grows instead of letting the copy spill outside its border.
    let height = 88.0_f32.max(galley.size().y + 40.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    ui.painter().rect_filled(rect, CARD_RADIUS, set_card(palette));
    ui.painter()
        .rect_stroke(rect, CARD_RADIUS, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
    ui.painter().galley(
        Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        Color32::PLACEHOLDER,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Sheet {
        ctx: Context,
        screen: Rect,
    }

    impl Sheet {
        fn new(app: &mut App, tab: SettingsTab) -> Self {
            let ctx = Context::default();
            fonts::install(&ctx);
            motion::set_enabled(&ctx, false);
            app.settings = Some(SettingsState::new(app, tab));
            Self {
                ctx,
                screen: Rect::from_min_size(Pos2::ZERO, Vec2::new(440.0, 580.0)),
            }
        }

        fn frame(&self, app: &mut App, events: Vec<egui::Event>) {
            self.ctx
                .run_ui(
                    egui::RawInput {
                        screen_rect: Some(self.screen),
                        events,
                        ..Default::default()
                    },
                    |_| draw(app, &self.ctx, self.screen),
                )
                .drop_without_applying_deltas();
        }

        fn click(&self, app: &mut App, id: Id) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                self.frame(app, vec![]);
                if self.ctx.read_response(id).is_some_and(|response| response.enabled()) {
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "missing control {id:?}");
                std::thread::yield_now();
            }
            self.frame(app, vec![]);
            let response = self.ctx.read_response(id).unwrap();
            // Popups may be translated to fit above or below the trigger.
            let to_screen = self
                .ctx
                .layer_transform_to_global(response.layer_id)
                .unwrap_or_default();
            let rect = to_screen * response.rect;
            assert!(self.screen.contains_rect(rect));
            self.frame(app, crate::test_support::click_at(rect.center()));
        }

        fn finish_operation(&self, app: &mut App) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while app.storage.busy() {
                app.poll_storage(&self.ctx);
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
        }
    }

    #[test]
    fn add_model_preserves_the_list_and_save_position_on_the_click_frame() {
        for populated in [false, true] {
            let (mut app, root) = crate::gui::app::tests::test_app("model-click-frame");
            let mut sheet = Sheet::new(&mut app, SettingsTab::Models);
            sheet.screen.max = egui::pos2(1160.0, 900.0);
            let mut state = app.settings.take().unwrap();
            start_form(&mut app, &mut state, "chatgpt", "chatgpt", false);
            if populated {
                state.saved_models.push(ModelEntry {
                    id: "test".into(),
                    ..Default::default()
                });
            }
            app.settings = Some(state);
            sheet.frame(&mut app, vec![]);
            sheet.frame(&mut app, vec![]);
            let save = Id::unique("settings-save-connection");
            let before = sheet.ctx.read_response(save).unwrap().rect;
            sheet.click(&mut app, Id::unique("settings-model-add"));
            assert!(app.settings.as_ref().unwrap().model_editor.is_some());
            assert_eq!(sheet.ctx.read_response(save).unwrap().rect, before);
            app.shutdown();
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn opening_a_named_profile_uses_its_service_and_keeps_the_profile_id() {
        let (mut app, root) = crate::gui::app::tests::test_app("named-form");
        app.cfg.connections.insert(
            "work".into(),
            ConnectionConfig {
                service: Some("custom".into()),
                api_style: Some(ApiStyle::Responses),
                ..Default::default()
            },
        );
        open_models(&mut app, &Context::default(), Some("work"), false);
        let state = app.settings.as_ref().unwrap();
        let form = state.connection_form.as_ref().unwrap();
        assert!(form.editing);
        assert_eq!(form.id, "work");
        assert_eq!(form.service.id, "custom");
        assert_eq!(state.style_draft, ApiStyle::Responses);
        app.shutdown();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn add_server_keeps_existing_controls_on_the_activation_frame() {
        let (mut app, root) = crate::gui::app::tests::test_app("server-click");
        app.cfg.mcp_servers.insert(
            "local".into(),
            McpServerConfig {
                command: Some("local".into()),
                ..Default::default()
            },
        );
        let mut sheet = Sheet::new(&mut app, SettingsTab::Tools);
        sheet.screen.max = egui::pos2(1160.0, 900.0);
        sheet.click(&mut app, Id::unique("settings-add-mcp"));
        assert!(app.settings.as_ref().unwrap().mcp_form.is_some());
        assert!(
            sheet
                .ctx
                .read_response(Id::unique(("settings-mcp-edit", "local")))
                .is_some()
        );
        app.shutdown();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn connection_footer_fits_confirmation_and_default_even_on_narrow_sheets() {
        for width in [100.0, 240.0, 310.0, 600.0] {
            let row = Rect::from_min_size(egui::pos2(50.0, 110.0), Vec2::new(width, CONTROL_HEIGHT));
            let [remove, make, save] = connection_actions(row, 145.0, 120.0, 67.0);
            for button in [remove, make, save] {
                assert!(button.left() >= row.left() && button.right() <= row.right() + 0.001);
            }
            assert!(!remove.intersects(save) && !make.intersects(remove) && !make.intersects(save));
            assert_eq!(make.top() == row.top(), width >= 348.0);
        }
    }

    #[test]
    fn conversation_pills_select_each_mode() {
        for (language, width) in [(Language::English, 780.0), (Language::Chinese, 980.0)] {
            let (mut app, root) = crate::gui::app::tests::test_app("conversation-pills");
            app.cfg.language = language;
            let mut sheet = Sheet::new(&mut app, SettingsTab::General);
            sheet.screen.max = egui::pos2(width, 900.0);
            sheet.frame(&mut app, Vec::new());
            sheet.frame(&mut app, Vec::new());
            assert_eq!(app.cfg.token_estimation, TokenEstimation::Typical);
            for (index, mode) in [TokenEstimation::Fast, TokenEstimation::Typical]
                .into_iter()
                .enumerate()
            {
                let id = Id::unique("settings-token-estimation").with(("seg", index));
                sheet.click(&mut app, id);
                assert_eq!(app.cfg.token_estimation, mode);
            }
            for (index, mode) in [ProgressUpdates::Off, ProgressUpdates::InjectOnly, ProgressUpdates::On]
                .into_iter()
                .enumerate()
            {
                let id = Id::unique("settings-progress-updates").with(("seg", index));
                sheet.click(&mut app, id);
                assert_eq!(app.cfg.progress_updates, mode);
            }
            for (index, mode) in [AutoTitles::Off, AutoTitles::FirstMessage, AutoTitles::PerMessage]
                .into_iter()
                .enumerate()
            {
                let id = Id::unique("settings-auto-titles").with(("seg", index));
                sheet.click(&mut app, id);
                assert_eq!(app.cfg.auto_titles, mode);
            }
            app.shutdown();
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[cfg(feature = "fiatlux")]
    #[test]
    fn fiatlux_naming_switch_tracks_auto_titles_and_remembers_its_choice() {
        let (mut app, root) = crate::gui::app::tests::test_app("fiatlux-title-switch");
        let mut sheet = Sheet::new(&mut app, SettingsTab::General);
        sheet.screen.max = egui::pos2(1280.0, 920.0);
        let id = Id::unique("fiatlux-auto-titles");
        let mode = Id::unique("settings-auto-titles");
        sheet.click(&mut app, id);
        assert!(app.local.prefs.auto_titles);
        let rect = sheet.ctx.read_response(id).unwrap().rect;
        assert!(
            rect.top()
                > sheet
                    .ctx
                    .read_response(mode.with(("seg", 1usize)))
                    .unwrap()
                    .rect
                    .bottom()
        );
        sheet.click(&mut app, mode.with(("seg", 0usize)));
        sheet.frame(&mut app, vec![]);
        sheet.frame(&mut app, vec![]);
        assert!(sheet.ctx.read_response(id).is_none());
        sheet.click(&mut app, mode.with(("seg", 2usize)));
        sheet.frame(&mut app, vec![]);
        assert!(sheet.ctx.read_response(id).is_some());
        assert!(app.local.prefs.auto_titles);
        app.shutdown();
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(feature = "fiatlux")]
    fn settle_fiatlux(app: &mut App, ctx: &egui::Context) {
        // Drain the real catalogue before installing fixtures, or the last queued save
        // before re-reading preferences. Neither completion runs in an isolated Sheet.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.local.reading() || app.local.dirty || app.local.unconfirmed {
            app.poll_local_models(ctx);
            app.flush_profile(ctx);
            assert!(
                std::time::Instant::now() < deadline,
                "Fiatlux background work did not finish"
            );
            std::thread::yield_now();
        }
    }

    #[cfg(feature = "fiatlux")]
    #[test]
    fn fiatlux_page_scopes_controls_to_available_models_and_saves_choices() {
        use super::super::local_models::Attention;
        let (mut app, root) = crate::gui::app::tests::test_app("fiatlux-page");
        let mut sheet = Sheet::new(&mut app, SettingsTab::Fiatlux);
        sheet.screen.max = egui::pos2(1280.0, 920.0);
        let default = Id::unique("fiatlux-default");
        let load = Id::unique("fiatlux-load");
        let eject = Id::unique("fiatlux-eject");
        let kv = Id::unique("fiatlux-attention");
        let effort = Id::unique("fiatlux-effort");
        sheet.frame(&mut app, vec![]);
        sheet.frame(&mut app, vec![]);
        assert!(!sheet.ctx.read_response(load).unwrap().enabled());
        assert!(sheet.ctx.read_response(eject).is_none());
        assert_eq!(app.local.path_edit, app.paths.root().join("models").to_string_lossy());
        assert_eq!(app.local.skel_edit, app.paths.root().join("skels").to_string_lossy());
        for id in [
            default.with("trigger"),
            kv.with(("seg", 0usize)),
            effort.with(("seg", 1usize)),
        ] {
            assert!(sheet.ctx.read_response(id).is_none());
        }
        settle_fiatlux(&mut app, &sheet.ctx);
        app.local.models = crate::gui::app::tests::fiatlux_samples();
        // A delayed completion is polled by App, not by this isolated sheet. Even
        // if opening the sample has already failed, cancellation must discard it.
        sheet.click(&mut app, load);
        let cancel = Id::unique("fiatlux-cancel");
        let width = sheet.ctx.read_response(load).unwrap().rect.width();
        sheet.frame(&mut app, vec![]);
        assert!(app.local.loading.percent().is_some());
        assert_eq!(sheet.ctx.read_response(cancel).unwrap().rect.width(), width);
        assert!(sheet.ctx.read_response(load).is_none());
        sheet.click(&mut app, cancel);
        app.poll_local_models(&sheet.ctx);
        assert!(matches!(app.local.loading, super::super::local_models::LoadState::Idle));
        sheet.click(&mut app, default.with("trigger"));
        sheet.frame(&mut app, vec![]);
        sheet.click(&mut app, default.with(("option", 1usize)));
        assert_eq!(app.local_current().unwrap().quantization, "Q2_0");
        sheet.frame(&mut app, vec![]);
        let attention = sheet.ctx.read_response(kv.with(("seg", 0usize))).unwrap().rect;
        let npu = sheet.ctx.read_response(Id::unique("fiatlux-enable-npu")).unwrap().rect;
        assert!(
            npu.top() > attention.bottom(),
            "NPU must follow the entire configuration card"
        );
        sheet.click(&mut app, effort.with(("seg", 2usize)));
        sheet.click(&mut app, kv.with(("seg", 1usize)));
        assert_eq!(app.local.prefs.effort.as_deref(), Some("medium"));
        assert_eq!(app.local.prefs.attention, Attention::Q8_0);
        let expected = app.local.prefs.default_model.clone();
        settle_fiatlux(&mut app, &sheet.ctx);
        app.local.prefs = Default::default();
        app.restore_local_models(&sheet.ctx);
        assert_eq!(app.local.prefs.default_model, expected);
        assert_eq!(app.local.prefs.attention, Attention::Q8_0);
        assert_eq!(app.local.prefs.effort.as_deref(), Some("medium"));
        app.shutdown();
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(feature = "fiatlux")]
    #[test]
    fn fiatlux_npu_is_gated_by_hardware_and_the_switch_not_the_model_path() {
        for language in [Language::English, Language::Chinese] {
            let (mut app, root) = crate::gui::app::tests::test_app("fiatlux-npu");
            app.cfg.language = language;
            let mut sheet = Sheet::new(&mut app, SettingsTab::Fiatlux);
            sheet.screen.max = egui::pos2(1280., 920.);
            let toggle = Id::unique("fiatlux-enable-npu");
            let skel = Id::unique("fiatlux-skel-path");
            app.local.snapdragon = false;
            app.local.prefs.npu = true;
            sheet.frame(&mut app, vec![]);
            sheet.frame(&mut app, vec![]);
            assert!(!sheet.ctx.read_response(toggle).unwrap().enabled());
            assert!(sheet.ctx.read_response(skel).is_none());
            app.local.snapdragon = true;
            app.local.prefs.npu = false;
            sheet.click(&mut app, toggle);
            sheet.frame(&mut app, vec![]);
            assert!(app.local.prefs.npu);
            assert!(sheet.ctx.read_response(skel).is_some());
            app.local.skel_edit = root.join("my-skels").to_string_lossy().into_owned();
            app.save_skel_path();
            settle_fiatlux(&mut app, &sheet.ctx);
            app.restore_local_models(&sheet.ctx);
            assert!(app.local.prefs.npu);
            assert!(app.local.skel_edit.ends_with("my-skels"));
            sheet.click(&mut app, toggle);
            sheet.frame(&mut app, vec![]);
            sheet.frame(&mut app, vec![]);
            assert!(sheet.ctx.read_response(skel).is_none());
            app.shutdown();
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn side_chat_pills_work_in_both_languages() {
        for language in [Language::Chinese, Language::English] {
            let (mut app, root) = crate::gui::app::tests::test_app("side-pills");
            app.cfg.language = language;
            // Keep the side-chat controls inside the viewport. The extra naming row
            // when automatic titles are on is exercised independently below.
            #[cfg(feature = "fiatlux")]
            {
                app.cfg.auto_titles = AutoTitles::Off;
            }
            let mut sheet = Sheet::new(&mut app, SettingsTab::General);
            sheet.screen.max = egui::pos2(1160.0, 1260.0);
            sheet.frame(&mut app, Vec::new());
            sheet.frame(&mut app, Vec::new());
            #[cfg(feature = "fiatlux")]
            {
                let id = Id::unique("settings-side-model");
                sheet.click(&mut app, id.with(("seg", 0usize)));
                assert!(app.local.prefs.side_chat);
                sheet.click(&mut app, id.with(("seg", 1usize)));
                assert!(!app.local.prefs.side_chat);
                assert_eq!(app.cfg.side_chat_model, SideChatModel::Session);
            }
            let mut bottom = 0.0;
            for (id, index) in [
                ("settings-side-model", 1usize + cfg!(feature = "fiatlux") as usize),
                ("settings-side-context", 0),
                ("settings-side-effort", 0),
            ] {
                let segment = Id::unique(id).with(("seg", index));
                sheet.click(&mut app, segment);
                let rect = sheet.ctx.read_response(segment).unwrap().rect;
                assert!(rect.top() > bottom, "out-of-order row: {id}");
                bottom = rect.bottom();
            }
            assert_eq!(app.cfg.side_chat_context, SideChatContext::Fresh);
            assert_eq!(app.cfg.side_chat_model, SideChatModel::Default);
            assert_eq!(app.cfg.side_chat_effort, SideChatEffort::Medium);
            app.shutdown();
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn wrapped_settings_text_stays_inside_the_padded_row_with_one_gap() {
        let ctx = Context::default();
        fonts::install(&ctx);
        for (title, desc) in [
            ("Session 标题\n第二行\nThird line", "Yesterday 昨天"),
            ("Settings", "First line\n第二行\nThird line"),
        ] {
            for width in [290.0, 640.0] {
                let spec = RowSpec {
                    title,
                    desc: Some(desc),
                    control: control_size(220.0),
                    extra_height: 0.0,
                };
                let mut height = 0.0;
                let mut output = ctx.run_ui(Default::default(), |ui| {
                    let layout = measure_row(ui, width, &spec, Palette::light());
                    height = layout.height;
                    let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(width, height));
                    draw_row_text(ui, rect, &spec, layout);
                });
                output.textures_delta.clear();
                let bounds: Vec<_> = output
                    .shapes
                    .iter()
                    .filter_map(|shape| {
                        let egui::Shape::Text(text) = &shape.shape else {
                            return None;
                        };
                        Some(text.galley.mesh_bounds.translate(text.pos.to_vec2()))
                    })
                    .collect();
                let [title, desc] = &bounds[..] else {
                    panic!("expected title and description")
                };
                assert!(title.top() >= ROW_PAD_Y - 1.0, "{bounds:?}");
                assert!(desc.top() - title.bottom() >= ROW_TEXT_GAP - 1.0, "{bounds:?}");
                assert!(desc.bottom() <= height - ROW_PAD_Y + 1.0, "{bounds:?}");
            }
        }
    }

    #[test]
    fn trash_and_confirmation_actions_share_a_physical_baseline() {
        for dpi in [1.0, 1.25, 1.5, 2.0] {
            let ctx = Context::default();
            fonts::install(&ctx);
            ctx.set_pixels_per_point(dpi);
            let mut output = ctx.run_ui(Default::default(), |ui| {
                for (index, label) in [
                    "Restore",
                    "Delete for good",
                    "Open",
                    "Move",
                    "Cancel",
                    "恢复",
                    "永久删除",
                    "Open 文件夹",
                ]
                .into_iter()
                .enumerate()
                {
                    let rect = Rect::from_center_size(Pos2::new(110.0, 34.0), Vec2::new(210.0, CONTROL_HEIGHT));
                    button_at(
                        ui,
                        rect.translate(Vec2::new(0.0, index as f32 * 40.0)),
                        label,
                        ButtonKind::Secondary,
                        Id::unique(("action", index)),
                        Palette::light(),
                    );
                }
            });
            let mut count = 0;
            let mut baseline = None;
            for shape in &output.shapes {
                let egui::Shape::Text(text) = &shape.shape else {
                    continue;
                };
                let axis = ((34.0 + count as f32 * 40.0) * dpi).round();
                let top = (text.pos.y * dpi).round() - axis;
                if text.galley.text().is_ascii() {
                    let y = top + widgets::galley_baseline(&text.galley) * dpi;
                    assert_eq!(*baseline.get_or_insert(y), y, "{} at {dpi}", text.galley.text());
                } else {
                    assert!((top + widgets::label_body_center(&text.galley) * dpi).abs() <= 0.51);
                }
                count += 1;
            }
            output.textures_delta.clear();
            assert_eq!(count, 8);
        }
    }

    #[test]
    fn trash_sheet_restores_an_openable_conversation() {
        let (mut app, root) = crate::gui::app::tests::test_app("trash-restore");
        let meta = app.store.create("C:/work").unwrap();
        app.index_session(meta.clone());
        app.open_session(&meta.id);
        assert!(app.start_batch(
            &Context::default(),
            vec![meta.id.clone()],
            super::super::SessionAction::Trash
        ));
        crate::gui::app::tests::finish_transfer(&mut app);
        let sheet = Sheet::new(&mut app, SettingsTab::Trash);
        let restore = Id::unique(("settings-trash-restore", meta.id.as_str()));
        sheet.click(&mut app, restore);
        let rect = sheet.ctx.read_response(restore).unwrap().rect;
        sheet.frame(&mut app, crate::test_support::click_at(rect.center()));
        let previous = sheet.ctx.read_response(restore).expect("keep the card during a write");
        assert_eq!(previous.rect, rect);
        assert!(!previous.enabled());
        sheet.finish_operation(&mut app);
        assert!(
            barehand_core::paths::entries(&app.paths.trash_dir())
                .unwrap()
                .next()
                .is_none()
        );
        assert!(app.storage.trash.pending());
        sheet.frame(&mut app, vec![]);
        assert!(!sheet.ctx.read_response(restore).unwrap().enabled());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.storage.trash.pending() {
            sheet.frame(&mut app, vec![]);
            assert!(std::time::Instant::now() < deadline);
        }
        assert!(app.storage.trash.value.as_ref().unwrap().is_empty());
        assert!(app.sessions.iter().any(|s| s.id == meta.id));
        app.open_session(&meta.id);
        assert_eq!(app.view_session.as_ref(), Some(&meta.id));
        drop(app);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn trash_sheet_typed_id_submits_by_enter_or_click() {
        for enter in [true, false] {
            let (mut app, root) = crate::gui::app::tests::test_app("trash-confirm");
            let id = app.store.create("C:/work").unwrap().id;
            app.store.trash(&id).unwrap();
            let sheet = Sheet::new(&mut app, SettingsTab::Trash);
            sheet.click(&mut app, Id::unique(("settings-trash-delete", id.as_str())));
            let dialog = Id::unique(("settings-trash-confirm", id.as_str()));
            sheet.frame(&mut app, vec![]);
            assert!(sheet.ctx.memory(|m| m.has_focus(dialog.with("input"))));
            let press = || {
                [true, false]
                    .map(|pressed| egui::Event::Key {
                        key: egui::Key::Enter,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    })
                    .to_vec()
            };
            sheet.frame(&mut app, press());
            assert!(!app.storage.busy());
            assert!(sheet.ctx.memory(|m| m.has_focus(dialog.with("input"))));
            sheet.frame(&mut app, vec![egui::Event::Paste(id)]);
            assert!(!app.storage.busy());
            if enter {
                sheet.frame(&mut app, press());
            } else {
                sheet.click(&mut app, dialog.with("confirm"));
            }
            assert!(app.storage.busy() && app.settings.as_ref().unwrap().trash_confirm.is_none());
            sheet.finish_operation(&mut app);
            assert!(
                barehand_core::paths::entries(&app.paths.trash_dir())
                    .unwrap()
                    .next()
                    .is_none()
            );
            drop(app);
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn workspace_trim_requires_an_explicit_second_click_even_with_no_managed_folders() {
        let (mut app, root) = crate::gui::app::tests::test_app("trim-modal");
        let sheet = Sheet::new(&mut app, SettingsTab::Workspaces);
        let open = Id::unique("settings-trim");
        let dialog = Id::unique("settings-trim-dialog");
        sheet.click(&mut app, open);
        assert!(app.settings.as_ref().unwrap().workspace_trim && !app.storage.busy());
        sheet.click(&mut app, dialog.with("cancel"));
        assert!(!app.settings.as_ref().unwrap().workspace_trim && !app.storage.busy());
        sheet.click(&mut app, open);
        sheet.click(&mut app, dialog.with("confirm"));
        assert!(app.storage.busy() && !app.settings.as_ref().unwrap().workspace_trim);
        app.settings = None;
        sheet.finish_operation(&mut app);
        assert!(app.storage.workspaces.value.is_some() && app.storage.workspaces.pending());
        drop(app);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn settings_sheet_fits_short_wide_and_offset_viewports() {
        for width in [420.0, 720.0, 1120.0, 1600.0] {
            for height in [200.0, 280.0, 440.0, 800.0, 1200.0] {
                let screen = Rect::from_min_size(Pos2::new(20.0, 40.0), Vec2::new(width, height));
                let panel = settings_panel(screen);
                assert!(screen.contains_rect(panel));
                assert!(panel.width() <= 1120.0 && panel.height() <= 800.0);
                assert_eq!(panel.center(), screen.center());
            }
        }
    }

    #[test]
    fn server_rows_reserve_measured_notice_error_and_action_bands() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        let title = "long-server-name-with-many-parts-".repeat(3);
        let notice = "Sign in to continue. 登录后再试。".repeat(4);
        let error = "The service is temporarily unavailable.\n".repeat(4);
        let buttons = [84.0, 56.0, 80.0];
        for dpi in [1.0, 1.25, 2.0] {
            ctx.set_pixels_per_point(dpi);
            for width in [192.0, 360.5, 720.0] {
                let mut slots = Vec::new();
                let mut card = Rect::NOTHING;
                let mut output = ctx.run_ui(Default::default(), |ui| {
                    ui.set_width(width);
                    slots = server_row(
                        ui,
                        width,
                        ServerCopy {
                            title: &title,
                            target: "destination",
                            notice: Some(&notice),
                            error: Some(&error),
                        },
                        &buttons,
                        Palette::light(),
                    );
                    card = ui.min_rect();
                });
                output.textures_delta.clear();
                assert_eq!(slots.len(), 3);
                assert!(slots.windows(2).all(|pair| pair[0].right() < pair[1].left()));
                assert!(slots.iter().all(|rect| card.contains_rect(*rect)));
                let rows: Vec<_> = output
                    .shapes
                    .iter()
                    .filter_map(|s| match &s.shape {
                        egui::Shape::Text(text) => Some(Rect::from_min_size(text.pos, text.galley.size())),
                        _ => None,
                    })
                    .collect();
                assert_eq!(rows.len(), 3);
                assert!(rows.windows(2).all(|pair| pair[0].bottom() < pair[1].top()));
                for row in rows {
                    assert!(card.expand(0.5).contains_rect(row), "{dpi}x {row:?} outside {card:?}");
                    assert!(slots.iter().all(|slot| !slot.intersects(row)), "{row:?} vs {slots:?}");
                }
            }
        }
    }

    #[test]
    fn form_body_reserves_its_footer_below_the_normal_scroll_minimum() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        let mut output = ctx.run_ui(Default::default(), |ui| {
            ui.set_width(189.5);
            ui.set_max_height(143.0);
            ui.add_space(60.0);
            let body = form_scroll(ui, 150.0)
                .id_salt("short-form")
                .show(ui, |ui| ui.add_space(900.0));
            assert!(body.inner_rect.height() > 0.0);
            ui.add_space(FORM_FOOTER_GAP);
            let (_, row) = ui.allocate_space(Vec2::new(189.5, CONTROL_HEIGHT));
            assert!(row.bottom() <= 143.5, "footer at {row:?}");
            let buttons = prompt_actions(row);
            assert!(buttons.iter().all(|b| row.contains_rect(*b)));
            assert!(buttons.windows(2).all(|pair| pair[0].right() < pair[1].left()));
        });
        output.textures_delta.clear();
    }

    #[test]
    fn section_actions_fit_narrow_forms_and_share_a_midline() {
        for widths in [vec![], vec![100.0], vec![172.0, 78.0], vec![180.0, 160.0, 70.0]] {
            for width in [30.0, 200.0, 276.0, 372.0, 720.0] {
                let stacked = !widths.is_empty() && width < section_actions_width(&widths) + 160.0;
                let row = Rect::from_min_size(
                    Pos2::new(32.0, 24.0),
                    Vec2::new(width, if stacked { 92.0 } else { 40.0 }),
                );
                let columns: Vec<_> = section_action_rects(row, &widths, stacked).collect();
                for column in &columns {
                    assert!(row.contains_rect(*column));
                }
                for pair in columns.windows(2) {
                    assert!(pair[0].right() <= pair[1].left());
                    assert_eq!(pair[0].center().y, pair[1].center().y);
                }
                if stacked {
                    assert!(columns.iter().all(|column| column.top() >= row.top() + 58.0));
                }
            }
        }
    }

    #[test]
    fn settings_rail_rows_ease_their_label_weight_and_ink_with_the_plate() {
        let ctx = Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, true);
        let palette = Palette::light();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 800.0));
        let panel = settings_panel(screen);
        let run = |time: f64, current: SettingsTab| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    predicted_dt: 1.0 / 60.0,
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    let _ = draw_nav_rows(ui, panel, current, Language::English, palette);
                },
            );
            output.textures_delta.clear();
            output.shapes
        };
        // Collect every painted text shape whose string matches from the nested shape tree.
        fn labels(shapes: &[egui::epaint::ClippedShape], title: &str) -> Vec<(String, f32)> {
            fn collect(shape: &egui::Shape, title: &str, out: &mut Vec<(String, f32)>) {
                match shape {
                    egui::Shape::Text(text) if text.galley.text() == title => {
                        out.push((
                            format!("{:?}", text.galley.job.sections[0].format.font_id.family),
                            text.opacity_factor,
                        ));
                    }
                    egui::Shape::Vec(items) => {
                        for item in items {
                            collect(item, title, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for clipped in shapes {
                collect(&clipped.shape, title, &mut out);
            }
            out
        }
        let title = SettingsTab::General.title(Language::English);
        let _ = run(0.0, SettingsTab::General);
        let settled = labels(&run(10.0, SettingsTab::General), title);
        assert_eq!(settled.len(), 1, "settled selected tab paints one face: {settled:?}");
        assert!(
            settled[0].0.contains("semibold") && settled[0].1 > 0.999,
            "settled selected tab is semibold: {settled:?}"
        );
        // Switching tabs leaves both faces on screen while the weight cross-fades.
        let fading = labels(&run(10.05, SettingsTab::Models), title);
        let regular = fading
            .iter()
            .find(|(family, _)| family.contains("regular"))
            .map(|(_, opacity)| *opacity);
        let semibold = fading
            .iter()
            .find(|(family, _)| family.contains("semibold"))
            .map(|(_, opacity)| *opacity);
        assert!(semibold.is_some(), "the incoming face starts fading in: {fading:?}");
        assert!(
            regular.is_none_or(|opacity| opacity < 0.999),
            "the outgoing face is already fading out or gone: {fading:?}"
        );
    }

    fn catalogue_model(id: &str) -> ModelEntry {
        ModelEntry {
            id: id.into(),
            context_window: Some(64_000),
            ..Default::default()
        }
    }

    #[test]
    fn discovery_rejects_queued_results_after_profile_reuse_without_disturbing_other_work() {
        let mut cfg = barehand_core::config::Config::default();
        let mut catalogues = super::super::AuthCatalogues::default();
        let now = Instant::now();
        let stale = catalogues.begin("work", None, now).unwrap();
        let other = catalogues.begin("home", None, now).unwrap();
        assert!(catalogues.begin("work", None, now).is_none());
        catalogues.invalidate("work");
        let current = catalogues.begin("work", None, now).unwrap();
        let mut deliver = |id: &str, cancel: &_, model| {
            catalogues.apply(&mut cfg, id.into(), "copilot", cancel, Ok(vec![catalogue_model(model)]))
        };
        assert!(stale.is_cancelled());
        assert!(!deliver("work", &stale, "obsolete"));
        assert!(!current.is_cancelled());
        assert!(deliver("work", &current, "replacement"));
        assert!(!deliver("work", &current, "duplicate"));
        assert!(deliver("home", &other, "independent"));
        assert_eq!(cfg.connections["work"].models.len(), 1);
        assert_eq!(cfg.connections["work"].models[0].id, "replacement");
        assert_eq!(cfg.connections["work"].default_model.as_deref(), Some("replacement"));
        assert_eq!(cfg.connections["home"].models[0].id, "independent");
    }

    #[test]
    fn discovery_respects_saved_lists_across_restart_and_resumes_on_clear() {
        let mut saved = ConnectionConfig::default();
        saved.models.push(catalogue_model("mine"));
        let mut catalogues = super::super::AuthCatalogues::default();
        let now = Instant::now();
        let stale = catalogues.begin("work", None, now).unwrap();
        catalogues.invalidate("work");
        assert!(stale.is_cancelled());
        assert!(catalogues.begin("work", Some(&saved), now).is_none());
        let mut saved: ConnectionConfig = serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
        let mut reopened = super::super::AuthCatalogues::default();
        assert!(reopened.begin("work", Some(&saved), now).is_none());
        saved.models.clear();
        assert!(reopened.begin("work", Some(&saved), now).is_some());
    }

    #[test]
    fn discovery_retries_failures_and_publishes_metadata_only_changes_once() {
        use super::super::{AUTH_MODELS_FRESH, AUTH_MODELS_RETRY, AuthCatalogues};
        let mut cfg = barehand_core::config::Config::default();
        let mut catalogues = AuthCatalogues::default();
        let now = Instant::now();
        let failed = catalogues.begin("work", None, now).unwrap();
        assert!(!catalogues.apply(&mut cfg, "work".into(), "copilot", &failed, Err("offline".into())));
        assert!(!cfg.connections.contains_key("work"));
        assert!(catalogues.begin("work", None, now).is_none());
        let token = catalogues
            .begin("work", None, Instant::now() + AUTH_MODELS_RETRY)
            .unwrap();
        let mut model = catalogue_model("same");
        assert!(catalogues.apply(&mut cfg, "work".into(), "copilot", &token, Ok(vec![model.clone()])));
        catalogues.pause_for_edit("work");
        assert!(
            catalogues
                .begin("work", cfg.connections.get("work"), now + AUTH_MODELS_RETRY)
                .is_none()
        );
        model.max_output = Some(8192);
        let interrupted = catalogues
            .begin("work", cfg.connections.get("work"), Instant::now() + AUTH_MODELS_FRESH)
            .unwrap();
        catalogues.pause_for_edit("work");
        assert!(interrupted.is_cancelled());
        for expected in [true, false] {
            let token = catalogues
                .begin("work", cfg.connections.get("work"), Instant::now() + AUTH_MODELS_FRESH)
                .unwrap();
            assert_eq!(
                catalogues.apply(&mut cfg, "work".into(), "copilot", &token, Ok(vec![model.clone()])),
                expected
            );
        }
        assert_eq!(cfg.connections["work"].models.len(), 1);
        assert_eq!(cfg.connections["work"].models[0].max_output, Some(8192));
    }

    #[test]
    fn discovery_removed_model_does_not_reappear_as_a_new_conversation_default() {
        let mut cfg = barehand_core::config::Config::default();
        let service = SERVICES.iter().find(|s| s.id == "custom").unwrap();
        let mut saved = ConnectionConfig::default();
        saved.models.push(catalogue_model("mine"));
        cfg.default_model = Some("work/mine".into());
        cfg.default_effort = Some("high".into());
        cfg.connections.insert("work".into(), saved);
        clear_removed_default(&mut cfg, "home", service, &[]);
        clear_removed_default(&mut cfg, "work", service, &[catalogue_model("mine")]);
        assert_eq!(cfg.default_model.as_deref(), Some("work/mine"));
        clear_removed_default(&mut cfg, "work", service, &[catalogue_model("other")]);
        assert!(cfg.default_model.is_none());
        assert!(cfg.default_effort.is_none());
    }

    #[test]
    fn discovery_disconnect_releases_the_fetch_button_and_reports_once() {
        let ctx = Context::default();
        let (done, disconnected) = std::sync::mpsc::channel();
        let worker = Worker::spawn(&ctx, "test-discovery-disconnect", move |_, sender| {
            drop(sender);
            done.send(()).unwrap();
        })
        .unwrap();
        let mut state = ModelDiscoveryUi {
            worker: Some(worker),
            ..Default::default()
        };
        disconnected.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(state.poll().unwrap().is_err());
        assert!(state.worker.is_none());
        assert!(state.poll().is_none());
    }

    #[test]
    fn discovery_consumes_a_result_once_and_target_change_cancels_pending_work() {
        use std::sync::mpsc;
        let ctx = Context::default();
        let (sent, received) = mpsc::channel();
        let mut state = ModelDiscoveryUi::default();
        state.sync_target("https://form.invalid/v1/", ApiStyle::Chat);
        state.set_note(DiscoveryNoteTone::Info, "old sign-in");
        state.discard();
        assert!(state.note().is_none());
        state.worker = Some(
            Worker::spawn(&ctx, "test-discovery-result", move |_, sender| {
                sender
                    .send(Ok(vec![ModelEntry {
                        id: "fixture".into(),
                        ..Default::default()
                    }]))
                    .unwrap();
                sent.send(()).unwrap();
            })
            .unwrap(),
        );
        received.recv_timeout(Duration::from_secs(5)).unwrap();
        state.sync_target(" https://form.invalid/v1 ", ApiStyle::Chat);
        assert_eq!(state.poll().unwrap().unwrap()[0].id, "fixture");
        assert!(state.poll().is_none());
        let (cancelled, seen) = mpsc::channel();
        state.worker = Some(
            Worker::spawn(&ctx, "test-discovery-cancel", move |cancel, _| {
                cancelled.send(cancel.wait_timeout(Duration::from_secs(5))).unwrap();
            })
            .unwrap(),
        );
        state.sync_target("https://different.invalid", ApiStyle::Chat);
        assert!(seen.recv_timeout(Duration::from_secs(5)).unwrap());
        assert!(state.poll().is_none());
        assert!(state.note().is_none());
    }

    #[test]
    fn dropping_auth_flow_cancels_without_waiting_on_the_window_thread() {
        use std::sync::mpsc;
        let (cancelled, seen) = mpsc::channel();
        assert!(accept_sign_in("old", "new", Ok("unused".into())).is_err());
        let flow = SignIn {
            worker: Worker::spawn(&Context::default(), "test-auth-lifetime", move |cancel, _| {
                cancelled.send(cancel.wait_timeout(Duration::from_secs(5))).unwrap();
            })
            .unwrap(),
            connection: "old".into(),
        };
        drop(flow);
        assert!(seen.recv_timeout(Duration::from_secs(5)).unwrap());
    }

    #[test]
    fn escape_dismisses_only_the_top_settings_surface() {
        let ctx = Context::default();
        for nested in [true, false] {
            let output = ctx.run_ui(
                egui::RawInput {
                    events: vec![egui::Event::Key {
                        key: egui::Key::Escape,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    }],
                    ..Default::default()
                },
                |_ui| {
                    if nested {
                        assert!(ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)));
                        assert!(!sheet_escape(&ctx, false));
                    } else {
                        assert!(!sheet_escape(&ctx, true));
                        assert!(sheet_escape(&ctx, false));
                        assert!(!sheet_escape(&ctx, false));
                    }
                },
            );
            output.drop_without_applying_deltas();
        }
    }

    #[test]
    fn narrow_rows_stack_their_controls() {
        assert!(row_stacked(400.0, 280.0));
        assert!(row_stacked(520.0, 330.0));
        assert!(!row_stacked(720.0, 280.0));
        assert!(!row_stacked(720.0, 40.0));
        assert_eq!(row_text_width(400.0, 280.0), 360.0);
    }

    #[test]
    fn section_spacing_is_independent_of_scopes_and_actions() {
        use crate::gui::app::tests::test_app;
        let (mut app, root) = test_app("settings-section-spacing");
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        fonts::install(&ctx);
        let palette = Palette::light();
        ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.set_width(480.0);
            let lead = SectionLead::BetweenSections;
            let button = |n| Some(("Reset", None, Id::unique(("section-reset", n))));
            for (width, action, extra) in [
                (480.0, None, 0.0),
                (480.0, button(1), 0.0),
                (160.0, button(2), 12.0 + CONTROL_HEIGHT),
            ] {
                let before = ui.cursor().top();
                ui.scope(|ui| {
                    section_head(&mut app, ui, width, "Title", action, lead, palette);
                });
                let used = ui.cursor().top() - before;
                assert_eq!(used, SECTION_GAP + CONTROL_HEIGHT + extra + SECTION_HEAD_GAP);
            }
            assert_eq!(section_top_space(SectionLead::ColumnTop), 0.0);
        })
        .drop_without_applying_deltas();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn only_auth_and_custom_services_are_addable() {
        let ids: Vec<&str> = addable_services().iter().map(|service| service.id).collect();
        assert_eq!(ids, vec!["chatgpt", "copilot", "vertex", "vertex-claude", "custom"]);
        assert!(!ids.contains(&"openai"));
        assert!(!ids.contains(&"anthropic"));
        assert_eq!(
            SERVICES
                .iter()
                .find(|service| service.id == "custom")
                .map(|service| service.name),
            Some("Custom API")
        );
    }

    #[test]
    fn custom_provider_ids_are_validated_before_they_become_connection_keys() {
        let free = |_candidate: &str| false;
        assert_eq!(
            custom_provider_id_error("", free).as_deref(),
            Some("Enter a Provider ID.")
        );
        assert!(custom_provider_id_error(" my-provider", free).is_some());
        assert!(custom_provider_id_error("my-provider ", free).is_some());
        assert!(custom_provider_id_error("my/provider", free).is_some());
        assert!(custom_provider_id_error("my\nprovider", free).is_some());
        assert!(custom_provider_id_error("openai", free).is_some());
        assert!(custom_provider_id_error("OpenAI", free).is_some());
        assert!(custom_provider_id_error("custom", free).is_some());
        assert!(custom_provider_id_error("taken", |id| id == "taken").is_some());
        assert!(custom_provider_id_error("my-provider", free).is_none());
        // Interior spaces are part of the id; only leading/trailing whitespace is refused.
        assert!(custom_provider_id_error("Work Gateway", free).is_none());
    }

    #[test]
    fn custom_saves_use_the_chosen_id_but_edits_never_move_an_existing_one() {
        let service = |id: &str| SERVICES.iter().find(|service| service.id == id).unwrap();
        let free = |_candidate: &str| false;
        assert_eq!(
            save_connection_id(service("custom"), false, "my-provider", "", free).unwrap(),
            "my-provider"
        );
        assert!(save_connection_id(service("custom"), false, "openai", "", free).is_err());
        // A built-in profile still uses the auto-numbered key it was started with.
        assert_eq!(
            save_connection_id(service("anthropic"), false, "ignored", "anthropic", free).unwrap(),
            "anthropic"
        );
        // An existing Custom profile is read-only: even a different draft cannot rename it, so the
        // credential and every saved session/model reference keep pointing at the same key.
        assert_eq!(
            save_connection_id(service("custom"), true, "renamed", "custom-2", free).unwrap(),
            "custom-2"
        );
        let legacy = ConnectionConfig {
            service: Some("custom".into()),
            label: Some("Work gateway".into()),
            ..ConnectionConfig::default()
        };
        assert_eq!(legacy.service_id("custom-2"), "custom");
        assert_eq!(legacy.label.as_deref(), Some("Work gateway"));
    }

    #[test]
    fn form_exit_guard_stays_up_until_the_replayed_ghost_finishes() {
        let mut closing = None;
        // The form painted and closed this frame; its ghost starts on the next one.
        advance_form_closing(&mut closing, true, false, 0.0, true);
        assert!(closing.is_some_and(|state| state.painted_open));
        // First frame without the form: the sweep begins the exit now, so the guard clock starts.
        advance_form_closing(&mut closing, false, false, 0.02, true);
        assert!(closing.is_some_and(|state| !state.painted_open));
        advance_form_closing(&mut closing, false, false, 0.10, true);
        assert!(closing.is_some(), "input stays blocked during the fade");
        advance_form_closing(&mut closing, false, false, 0.21, true);
        assert!(closing.is_none(), "the guard is released with the ghost");
        // A new form cancels any leftover guard immediately.
        let mut opening = Some(FormClosing {
            started: 0.0,
            painted_open: false,
        });
        advance_form_closing(&mut opening, false, true, 0.05, true);
        assert!(opening.is_none());
        // Reduced motion snaps the panel away; no guard should linger.
        let mut reduced = Some(FormClosing {
            started: 0.0,
            painted_open: false,
        });
        advance_form_closing(&mut reduced, true, false, 0.05, false);
        assert!(reduced.is_none());
    }

    #[test]
    fn models_subpage_direction_follows_the_add_edit_navigation() {
        assert_eq!(models_view_key(ModelsView::List), "settings-models-list");
        assert_eq!(models_view_key(ModelsView::PickService), "settings-models-pick");
        assert_eq!(models_view_key(ModelsView::Form), "settings-models-form");
        assert_eq!(models_enter_sign(None, ModelsView::List), 1.0);
        assert_eq!(models_enter_sign(Some(ModelsView::List), ModelsView::PickService), 1.0);
        assert_eq!(models_enter_sign(Some(ModelsView::PickService), ModelsView::Form), 1.0);
        assert_eq!(models_enter_sign(Some(ModelsView::List), ModelsView::Form), 1.0);
        assert_eq!(models_enter_sign(Some(ModelsView::Form), ModelsView::List), -1.0);
        assert_eq!(models_enter_sign(Some(ModelsView::Form), ModelsView::PickService), -1.0);
    }

    #[test]
    fn tab_page_direction_follows_the_rail_order() {
        assert_eq!(settings_tab_key(SettingsTab::General), "settings-tab-general");
        assert_eq!(settings_tab_key(SettingsTab::About), "settings-tab-about");
        assert_eq!(tab_enter_sign(None, SettingsTab::General), 1.0);
        assert_eq!(tab_enter_sign(Some(SettingsTab::General), SettingsTab::Models), 1.0);
        assert_eq!(tab_enter_sign(Some(SettingsTab::Models), SettingsTab::General), -1.0);
        assert_eq!(tab_enter_sign(Some(SettingsTab::Trash), SettingsTab::About), 1.0);
        assert_eq!(tab_enter_sign(Some(SettingsTab::About), SettingsTab::Models), -1.0);
    }

    #[test]
    fn models_subpage_switches_leave_a_short_exit_ghost_and_release_it() {
        use barehand_ui::motion;

        let ctx = Context::default();
        motion::set_enabled(&ctx, true);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0));
        let marker_size = |view: ModelsView| match view {
            ModelsView::List => Vec2::new(31.0, 17.0),
            ModelsView::PickService => Vec2::new(29.0, 19.0),
            ModelsView::Form => Vec2::new(27.0, 21.0),
        };
        let frame = |time: f64, view: ModelsView| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    let layer = ui.layer_id();
                    let start = motion::mark(ui.ctx(), layer);
                    let size = marker_size(view);
                    ui.painter()
                        .rect_filled(Rect::from_min_size(Pos2::new(40.0, 40.0), size), 0.0, Color32::WHITE);
                    let end = motion::mark(ui.ctx(), layer);
                    motion::remember_slide(
                        ui.ctx(),
                        Id::unique(("settings-models-page", models_view_key(view))),
                        layer,
                        start..end,
                        Vec2::new(0.0, -motion::RISE_FROM),
                        motion::SLIDE_SECONDS,
                    );
                    motion::sweep_foreground(ui.ctx(), screen);
                },
            );
            let shapes = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Rect(rect) => {
                        Some((rect.rect.size(), rect.fill, clipped.transform_after_tessellation))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            output.textures_delta.clear();
            shapes
        };

        let _ = frame(0.0, ModelsView::Form);
        let _ = frame(0.05, ModelsView::Form);
        // Returning to the list from the form: the list itself starts entering while the form's
        // last full frame is replayed as a fading ghost.
        let switched = frame(0.10, ModelsView::List);
        assert!(
            switched
                .iter()
                .any(|(size, _, _)| *size == marker_size(ModelsView::Form)),
            "the old form frame is replayed instead of vanishing"
        );
        assert!(
            switched
                .iter()
                .any(|(size, _, _)| *size == marker_size(ModelsView::List)),
            "the new list is painted immediately; there is no empty intermediate frame"
        );
        // An unrelated repaint of the same subpage advances the exit instead of restarting it.
        let repainted = frame(0.14, ModelsView::List);
        let repainted_alpha = repainted
            .iter()
            .find(|(size, _, _)| *size == marker_size(ModelsView::Form))
            .map(|(_, fill, _)| fill.a())
            .expect("the old form ghost is still fading");
        assert!(repainted_alpha > 0 && repainted_alpha < 255);
        let mid = frame(0.18, ModelsView::List);
        let mid_alpha = mid
            .iter()
            .find(|(size, _, _)| *size == marker_size(ModelsView::Form))
            .map(|(_, fill, _)| fill.a())
            .expect("the old form ghost is still fading");
        assert!(
            mid_alpha < repainted_alpha,
            "the exit clock is not restarted by a repaint"
        );
        assert!(
            mid.iter()
                .any(|(size, fill, transform)| *size == marker_size(ModelsView::Form)
                    && fill.a() < 255
                    && *transform != egui::emath::TSTransform::IDENTITY),
            "the old form frame exits with fade and movement"
        );
        let done = frame(0.35, ModelsView::List);
        assert!(
            !done.iter().any(|(size, _, _)| *size == marker_size(ModelsView::Form)),
            "the exit ghost is released after the slide clock"
        );
    }

    #[test]
    fn menubar_limits_are_live_independent_bounded_and_reset_together() {
        use crate::gui::app::tests::test_app;
        use crate::test_support::click_at;
        use barehand_core::config::MenubarLimits;
        let (mut app, root) = test_app("appearance-menubar");
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        app.cfg.language = Language::English;
        let frame = |app: &mut App, width, events| {
            let out = ctx.run_ui(
                egui::RawInput {
                    events,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 1600.0))),
                    ..Default::default()
                },
                |ui| {
                    draw_appearance_page(app, ui, width, app.palette);
                },
            );
            let headings: Vec<_> = out
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) if matches!(t.galley.text(), "Interface" | "Menu" | "Text") => {
                        Some(t.galley.text())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(headings, ["Interface", "Menu", "Text"]);
            let mut bottom = None;
            let mut gaps = Vec::new();
            for shape in &out.shapes {
                match &shape.shape {
                    egui::Shape::Rect(r) if (r.rect.width() - width).abs() < 0.5 && r.fill == set_card(app.palette) => {
                        bottom = Some(r.rect.bottom());
                    }
                    egui::Shape::Text(label) if matches!(label.galley.text(), "Menu" | "Text") => {
                        gaps.push(label.pos.y + widgets::midline_center(&label.galley) - bottom.unwrap());
                    }
                    _ => {}
                }
            }
            assert!((gaps[0] - gaps[1]).abs() < 0.5, "uneven section heading axes: {gaps:?}");
            out.drop_without_applying_deltas();
        };
        for width in [720.0, 364.0] {
            for _ in 0..2 {
                frame(&mut app, width, vec![]);
            }
            let click = |app: &mut App, id| {
                let rect = ctx.read_response(id).unwrap().rect;
                assert!(rect.left() >= 0.0 && rect.right() <= width);
                frame(app, width, click_at(rect.center()));
                frame(app, width, vec![]);
                assert_eq!(rect, ctx.read_response(id).unwrap().rect);
            };
            let id = |name: &str| Id::unique(("menubar-limit", name));
            let shown = app.cfg.show_menubar_provider;
            click(&mut app, Id::unique("settings-menubar-provider"));
            assert_eq!(app.cfg.show_menubar_provider, !shown);
            click(&mut app, id("conversations").with("plus"));
            click(&mut app, id("sessions").with("minus"));
            click(&mut app, id("projects").with("plus"));
            assert_eq!(
                app.cfg.menubar_limits,
                MenubarLimits {
                    conversations: 4,
                    sessions: 5,
                    projects: 5
                }
            );
            app.cfg.menubar_limits.sessions = 1;
            app.cfg.menubar_limits.projects = 60;
            frame(&mut app, width, vec![]);
            click(&mut app, id("sessions").with("minus"));
            click(&mut app, id("projects").with("plus"));
            assert_eq!(
                app.cfg.menubar_limits,
                MenubarLimits {
                    conversations: 4,
                    sessions: 1,
                    projects: 60
                }
            );
            click(&mut app, Id::unique("menubar-limits-reset"));
            assert!(app.cfg.menubar_limits.is_default());
        }
        drop(app);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn appearance_tab_is_named_appearance_while_first_category_is_interface() {
        assert_eq!(SettingsTab::Appearance.title(Language::English), "Appearance");
        assert_eq!(SettingsTab::Appearance.title(Language::Chinese), "外观");
        assert_eq!(APPEARANCE_SECTION, ("Interface", "界面"));
        assert_ne!(
            SettingsTab::Appearance.title(Language::English),
            t(Language::English, APPEARANCE_SECTION.0, APPEARANCE_SECTION.1)
        );
    }

    #[test]
    fn oauth_forms_hide_the_fields_the_sign_in_owns() {
        let service = |id: &str| SERVICES.iter().find(|service| service.id == id).unwrap();
        assert!(add_form_is_sign_in_only(service("chatgpt"), false));
        assert!(add_form_is_sign_in_only(service("copilot"), false));
        assert!(!add_form_is_sign_in_only(service("chatgpt"), true));
        assert!(!add_form_is_sign_in_only(service("copilot"), true));
        assert!(!add_form_is_sign_in_only(service("vertex"), false));
        assert!(!add_form_is_sign_in_only(service("vertex-claude"), false));
        assert!(!add_form_is_sign_in_only(service("custom"), false));
        assert!(auth_owns_base(service("chatgpt")));
        assert!(auth_owns_base(service("copilot")));
        assert!(!auth_owns_base(service("vertex")));
        assert!(!auth_owns_base(service("custom")));
    }

    #[test]
    fn discovered_models_preserve_builtins_and_saved_entries() {
        let service = SERVICES.iter().find(|service| service.id == "anthropic").unwrap();
        let mut models = vec![ModelEntry {
            id: "my-model".into(),
            label: "My label".into(),
            ..ModelEntry::default()
        }];
        let added = merge_discovered_models(
            service,
            &mut models,
            &[
                ModelEntry {
                    id: "my-model".into(),
                    label: "Fetched duplicate".into(),
                    context_window: Some(128_000),
                    max_output: Some(32_000),
                    ..ModelEntry::default()
                },
                ModelEntry {
                    id: "new-model".into(),
                    label: "New model".into(),
                    context_window: Some(64_000),
                    ..ModelEntry::default()
                },
            ],
        );
        assert_eq!(added, model_discovery::Merge { added: 1, updated: 1 });
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].label, "My label");
        assert_eq!(models[0].context_window, Some(128_000));
        assert_eq!(models[0].max_output, Some(32_000));
        assert_eq!(models[1].id, "new-model");
        let added = merge_discovered_models(
            service,
            &mut models,
            &[ModelEntry {
                id: "claude-opus-5-5".into(),
                ..ModelEntry::default()
            }],
        );
        assert_eq!(added, model_discovery::Merge::default());
        assert!(!models.iter().any(|model| model.id == "claude-opus-5-5"));
    }

    #[test]
    fn discovery_selects_a_default_only_when_the_service_needs_one() {
        let service = |id: &str| SERVICES.iter().find(|service| service.id == id).unwrap();
        let models = [ModelEntry {
            id: "first-fetched".into(),
            ..ModelEntry::default()
        }];
        let mut draft = String::new();
        assert!(select_first_default(service("xai"), &mut draft, &models));
        assert_eq!(draft, "first-fetched");

        let mut draft = String::new();
        assert!(!select_first_default(service("anthropic"), &mut draft, &models));
        assert!(draft.is_empty());

        let mut draft = "already-set".into();
        assert!(!select_first_default(service("xai"), &mut draft, &models));
        assert_eq!(draft, "already-set");
    }

    #[test]
    fn cache_keepalive_fields_accept_blank_defaults_and_reject_out_of_range_values() {
        assert!(shows_cache_keepalive(ApiStyle::Anthropic));
        assert!(!shows_cache_keepalive(ApiStyle::Chat));
        assert!(!shows_cache_keepalive(ApiStyle::Responses));
        assert_eq!(parse_cache_interval("").unwrap(), None);
        assert_eq!(parse_cache_interval("240").unwrap(), Some(240));
        assert_eq!(parse_cache_interval("0").unwrap(), Some(0));
        assert!(parse_cache_interval("86401").is_err());
        assert_eq!(parse_cache_max("").unwrap(), None);
        assert_eq!(parse_cache_max("3").unwrap(), Some(3));
        assert!(parse_cache_max("201").is_err());
    }

    #[test]
    fn saved_model_limits_and_efforts_are_parsed_safely() {
        assert_eq!(parse_limit_input("", "Context window").unwrap(), None);
        assert_eq!(parse_limit_input("128000", "Context window").unwrap(), Some(128_000));
        assert_eq!(parse_limit_input("128K", "Context window").unwrap(), Some(128_000));
        assert_eq!(parse_limit_input("1.05M", "Context window").unwrap(), Some(1_050_000));
        assert!(parse_limit_input("0", "Context window").is_err());
        assert!(parse_limit_input("lots", "Context window").is_err());
        assert_eq!(
            parse_effort_input("low, HIGH  medium low").unwrap(),
            vec!["low", "high", "medium"]
        );
        assert_eq!(parse_effort_input("persistent").unwrap(), vec!["persistent"]);
        assert!(parse_effort_input("turbo").unwrap_err().contains("ultra or persistent"));
    }

    #[test]
    fn making_a_model_default_does_not_opt_into_persistent_as_a_fallback() {
        let (mut app, root) = crate::gui::app::tests::test_app("default-effort");
        app.connections[0].style = ApiStyle::Responses;
        app.connections[0].connected = true;
        app.connections[0].models = vec![ModelEntry {
            id: "fixture".into(),
            efforts: vec!["persistent".into(), "low".into()],
            ..Default::default()
        }];
        let reference = barehand_core::models::ModelRef {
            provider: app.connections[0].id.clone(),
            model: "fixture".into(),
        };
        let choice = crate::connections::resolve_model(&app.connections, &reference).unwrap();
        app.cfg.default_effort = None;
        set_default_model(&mut app, &choice);
        assert_eq!(app.cfg.default_effort.as_deref(), Some("low"));
        app.cfg.default_effort = Some("persistent".into());
        set_default_model(&mut app, &choice);
        assert_eq!(app.cfg.default_effort.as_deref(), Some("persistent"));
        app.connections[0].style = ApiStyle::Chat;
        set_default_model(&mut app, &choice);
        assert_eq!(app.cfg.default_effort.as_deref(), Some("low"));
        app.shutdown();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn saved_model_editor_validates_and_keeps_hidden_metadata() {
        let mut editor = ModelEditor::new();
        editor.id = " custom ".into();
        editor.label = " My model ".into();
        editor.context_window = "128k".into();
        editor.max_output = "16k".into();
        editor.efforts = "low, high, low".into();
        let built = editor.build(&[]).unwrap();
        assert_eq!(built.id, "custom");
        assert_eq!(built.label, "My model");
        assert_eq!(built.context_window, Some(128_000));
        assert_eq!(built.max_output, Some(16_000));
        assert_eq!(built.efforts, vec!["low", "high"]);
        assert_eq!(built.input_modalities, ["text"]);

        editor.max_output = "256k".into();
        assert!(editor.build(&[]).unwrap_err().contains("Max output cannot exceed"));
        let mut duplicate = ModelEditor::new();
        duplicate.id = "custom".into();
        assert!(duplicate.build(std::slice::from_ref(&built)).is_err());

        let original = ModelEntry {
            id: "custom".into(),
            label: "Old label".into(),
            context_window: Some(128_000),
            max_output: Some(1_000),
            efforts: vec!["low".into()],
            input_modalities: vec!["text".into(), "image".into()],
            delegate_allowed: false,
        };
        let mut edit = ModelEditor::from_entry(0, &original);
        edit.label.clear();
        edit.context_window.clear();
        assert!(
            edit.build(std::slice::from_ref(&original))
                .unwrap_err()
                .contains("context window")
        );
        edit.context_window = "64K".into();
        edit.max_output.clear();
        edit.efforts.clear();
        let edited = edit.build(std::slice::from_ref(&original)).unwrap();
        assert_eq!(edited.id, "custom");
        assert!(edited.label.is_empty());
        assert_eq!(edited.context_window, Some(64_000));
        assert_eq!(edited.max_output, None);
        assert!(edited.efforts.is_empty());
        assert_eq!(edited.input_modalities, original.input_modalities);
        assert!(!edited.delegate_allowed);

        let mut full = ModelEditor::new();
        full.id = "ears".into();
        full.context_window = "1M".into();
        full.input_type = InputType::Full;
        assert_eq!(full.build(&[]).unwrap().input_modalities, ["text", "image", "audio"]);
        edit.input_type = InputType::Text;
        assert_eq!(
            edit.build(std::slice::from_ref(&original)).unwrap().input_modalities,
            ["text"]
        );
    }

    #[test]
    fn saved_model_editor_commits_and_tracks_a_renamed_default() {
        let service = SERVICES.iter().find(|service| service.id == "xai").unwrap();
        let mut models = Vec::new();
        let mut default = String::new();
        let mut editor = ModelEditor::new();
        editor.id = "one".into();
        editor.context_window = "64K".into();
        apply_model_editor(&editor, service, &mut models, &mut default).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(default, "one");

        let mut edit = ModelEditor::from_entry(0, &models[0]);
        edit.id = "renamed".into();
        edit.max_output = "8K".into();
        apply_model_editor(&edit, service, &mut models, &mut default).unwrap();
        assert_eq!(models[0].id, "renamed");
        assert_eq!(models[0].max_output, Some(8_000));
        assert_eq!(default, "renamed");

        let mut another = ModelEditor::new();
        another.id = "two".into();
        another.context_window = "32K".into();
        apply_model_editor(&another, service, &mut models, &mut default).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(default, "renamed");

        let mut invalid = ModelEditor::new();
        invalid.id = "three".into();
        invalid.context_window = "0".into();
        assert!(apply_model_editor(&invalid, service, &mut models, &mut default).is_err());
        assert_eq!(models.len(), 2);
    }

    #[test]
    fn barehand_group_ends_with_about_and_only_shows_fiatlux_when_enabled() {
        #[cfg(not(feature = "fiatlux"))]
        let expected = [SettingsTab::About];
        #[cfg(feature = "fiatlux")]
        let expected = [SettingsTab::Fiatlux, SettingsTab::About];
        for language in [Language::English, Language::Chinese] {
            let start = ALL_TABS
                .iter()
                .position(|tab| tab.group_before(language) == Some("Barehand"))
                .unwrap();
            assert_eq!(ALL_TABS[start..], expected);
            assert!(
                ALL_TABS[start + 1..]
                    .iter()
                    .all(|tab| tab.group_before(language).is_none())
            );
        }
    }

    #[test]
    fn every_settings_tab_has_a_chinese_name_and_lede() {
        for tab in ALL_TABS {
            let english = tab.title(Language::English);
            let chinese = tab.title(Language::Chinese);
            assert!(!english.is_empty() && !chinese.is_empty(), "{tab:?} needs a name");
            #[cfg(feature = "fiatlux")]
            if tab == SettingsTab::Fiatlux {
                assert_eq!((english, chinese), ("Fiatlux", "Fiatlux"));
                assert_eq!(
                    tab.lede(Language::English),
                    "The built-in local reasoning module of Barehand."
                );
                assert_eq!(tab.lede(Language::Chinese), "Barehand 内置的本地推理模块。");
                continue;
            }
            assert_ne!(english, chinese, "{tab:?} should be translated");
            if tab == SettingsTab::About {
                continue;
            }
            assert_ne!(
                tab.lede(Language::English),
                tab.lede(Language::Chinese),
                "{tab:?} should have a translated lede"
            );
        }
        assert_eq!(
            SettingsTab::General.title(Language::Chinese),
            "通用",
            "the rail keeps the reference's short Chinese names"
        );
    }

    #[test]
    fn connection_status_speaks_both_languages() {
        let config = barehand_core::config::Config::default();
        let connections = crate::connections::resolve_connections(&config);
        for connection in &connections {
            let (english, ready) = connection_status(connection, Language::English);
            let (chinese, chinese_ready) = connection_status(connection, Language::Chinese);
            assert_eq!(ready, chinese_ready, "both languages agree on readiness");
            assert!(!english.is_empty() && !chinese.is_empty());
            assert_ne!(english, chinese, "{} needs a translation", connection.id);
        }
    }

    #[test]
    fn mcp_edits_are_atomic_and_keep_only_applicable_hidden_settings() {
        let local = McpServerConfig {
            command: Some("tools".into()),
            cwd: Some(r"C:\my work".into()),
            ..Default::default()
        };
        let remote = McpServerConfig {
            url: Some("https://one.example/mcp".into()),
            oauth: Some(Default::default()),
            ..Default::default()
        };
        let original = BTreeMap::from([
            ("local".to_owned(), local.clone()),
            ("remote".to_owned(), remote.clone()),
        ]);
        let mut servers = original.clone();
        let mut form = McpForm {
            name: " remote ".into(),
            command: "tools".into(),
            ..Default::default()
        };
        let save = |servers: &mut _, form: &_| apply_mcp_form(servers, form, Language::English);
        assert!(save(&mut servers, &form).is_err());
        form.original = Some("local".into());
        assert!(save(&mut servers, &form).is_err());
        assert_eq!(servers, original);
        form.name = "renamed".into();
        save(&mut servers, &form).unwrap();
        assert!(!servers.contains_key("local"));
        assert_eq!(servers["renamed"], local);
        form = McpForm {
            original: Some("remote".into()),
            name: "remote".into(),
            url: remote.url.clone().unwrap(),
            ..Default::default()
        };
        save(&mut servers, &form).unwrap();
        assert_eq!(servers["remote"], remote);
        form.url = "https://two.example/mcp".into();
        save(&mut servers, &form).unwrap();
        assert!(servers["remote"].oauth.is_none());
    }

    #[test]
    fn mcp_form_errors_speak_both_languages() {
        let mut form = McpForm {
            name: "bad name!".into(),
            ..McpForm::default()
        };
        let english = build_mcp_spec(&form, Language::English).unwrap_err();
        let chinese = build_mcp_spec(&form, Language::Chinese).unwrap_err();
        assert_ne!(english, chinese);
        assert!(english.contains("letters"));
        assert!(chinese.contains("服务器名称"));

        form.name = "files".into();
        let empty_en = build_mcp_spec(&form, Language::English).unwrap_err();
        let empty_zh = build_mcp_spec(&form, Language::Chinese).unwrap_err();
        assert!(empty_en.contains("command line or a URL"));
        assert!(empty_zh.contains("命令行"));

        // A valid command line still builds a spec in either language.
        form.command = "npx -y server".into();
        let spec = build_mcp_spec(&form, Language::Chinese).unwrap();
        assert_eq!(spec.0, "files");
    }

    #[test]
    fn connection_effort_and_extra_fields_are_validated() {
        assert_eq!(parse_single_effort("  ").unwrap(), None);
        assert_eq!(parse_single_effort(" HIGH ").unwrap(), Some("high".into()));
        assert_eq!(parse_single_effort("persistent").unwrap(), Some("persistent".into()));
        assert!(parse_single_effort("turbo").is_err());
        assert!(
            parse_single_effort("turbo")
                .unwrap_err()
                .contains("ultra or persistent")
        );

        assert!(parse_extra_request("   ").unwrap().is_empty());
        assert!(parse_extra_request("null").is_err());
        assert!(parse_extra_request("[1, 2]").is_err());
        assert!(parse_extra_request("{not-json}").is_err());
        let fields =
            parse_extra_request(r#"{"temperature": 0.3, "top_p": 0.9, "reasoning": {"summary": "auto"}}"#).unwrap();
        assert_eq!(fields.len(), 3);
        assert_eq!(fields["temperature"], serde_json::json!(0.3));
        assert_eq!(fields["reasoning"]["summary"], "auto");
        // Fields the dialect builds itself cannot be redirected from Settings.
        assert!(parse_extra_request(r#"{"model": "other"}"#).is_err());
        assert!(parse_extra_request(r#"{"stream": false}"#).is_err());

        let config = ConnectionConfig {
            default_effort: Some("high".into()),
            extra_request: fields,
            ..Default::default()
        };
        let text = extra_request_text(&config);
        assert!(text.contains("temperature"));
        assert_eq!(parse_extra_request(&text).unwrap(), config.extra_request);
    }
    #[test]
    fn modal_forms_respect_the_available_window_width() {
        for width in [320.0, 396.0, 560.0, 900.0, 1120.0] {
            for preferred in [760.0, 860.0] {
                let form = form_width(width, preferred);
                assert!(form <= width - 24.0 && form <= preferred);
            }
        }
    }

    #[test]
    fn shared_control_geometry_fits_narrow_rows_and_multiline_fields() {
        for width in [200.0, 320.0, 520.0, 720.0] {
            let row = Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(width, 180.0));
            for preferred in [40.0, 160.0, 280.0, 600.0] {
                for height in [CONTROL_HEIGHT, 64.0] {
                    let field = text_area_rect(row, preferred, height, 0.0);
                    assert!(row.contains_rect(field));
                    assert!(field.width() <= width - ROW_PAD_X * 2.0);
                }
            }
        }
    }

    #[test]
    fn card_controls_follow_wrapped_text_and_leave_room_for_a_panel() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        let specs = [
            RowSpec {
                title: "Title",
                desc: Some("A description that can wrap on a narrow page."),
                control: control_size(240.0),
                extra_height: 90.0,
            },
            RowSpec {
                title: "Next",
                desc: None,
                control: Vec2::new(40.0, 64.0),
                extra_height: 0.0,
            },
        ];
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            for width in [240.0, 720.0] {
                let slots = draw_rows(ui, width, &specs, Palette::light());
                assert_eq!(slots.len(), 2);
                assert_eq!(slots[1].height(), 64.0);
                assert!(slots[0].bottom() + specs[0].extra_height + 2.0 * ROW_PAD_Y <= slots[1].top() + 0.01);
                assert!((slots[0].right() - slots[1].right()).abs() < 0.01);
                assert_eq!(slots[0].width(), 240.0_f32.min(width - 2.0 * ROW_PAD_X));
            }
        });
        output.textures_delta.clear();
    }

    #[test]
    fn a_row_with_details_keeps_its_control_on_the_text_axis() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        let spec = RowSpec {
            title: "GitHub Copilot",
            desc: Some(
                "Sign in with your GitHub account; Barehand talks to Copilot through the account \
                 endpoint and keeps the device code under the button until you finish.",
            ),
            control: control_size(COPILOT_CONTROL_WIDTH),
            extra_height: COPILOT_PANEL_EXTRA,
        };
        let mut heights = Vec::new();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            heights.push(measure_row(ui, 720.0, &spec, Palette::light()).height);
            heights.push(measure_row(ui, 300.0, &spec, Palette::light()).height);
        });
        output.textures_delta.clear();
        for (width, height) in [(720.0_f32, heights[0]), (300.0, heights[1])] {
            let row = Rect::from_min_size(Pos2::new(0.0, 10.0), Vec2::new(width, height));
            let control = text_area_rect(row, spec.control.x, CONTROL_HEIGHT, COPILOT_PANEL_EXTRA);
            if !row_stacked(width, spec.control.x) {
                // The label block and the button share one centre line, and it is the block's
                // centre rather than the centre of the row that also holds the panel.
                assert!((control.center().y - row_axis_y(row, COPILOT_PANEL_EXTRA)).abs() < 0.001);
                assert!(row_axis_y(row, COPILOT_PANEL_EXTRA) < row.center().y - 1.0);
            }
            // The whole device-code panel fits inside the row with its normal bottom padding.
            let panel_bottom = control.bottom() + COPILOT_PANEL_EXTRA;
            assert!(panel_bottom <= row.bottom() - ROW_PAD_Y + 0.001);
            assert!(row.contains_rect(control));
        }
    }

    #[test]
    fn saving_the_side_chat_prompt_maps_blank_default_and_custom_values() {
        assert_eq!(side_prompt_config_value(""), Some(String::new()));
        assert_eq!(side_prompt_config_value("  \n\t"), Some(String::new()));
        assert_eq!(side_prompt_config_value(super::super::side_chat::DEFAULT_PROMPT), None);
        assert_eq!(
            side_prompt_config_value("A custom memory pass."),
            Some("A custom memory pass.".to_owned())
        );
    }

    #[test]
    fn failed_plan_limit_checks_are_retried_when_due_instead_of_spinning() {
        let start = Instant::now();
        assert_eq!(
            plan_limit_retry_wait(start + Duration::from_secs(10), start),
            Some(PLAN_LIMIT_RETRY - Duration::from_secs(10))
        );
        assert_eq!(plan_limit_retry_wait(start + PLAN_LIMIT_RETRY, start), None);
        assert_eq!(
            plan_limit_retry_wait(start + PLAN_LIMIT_RETRY + Duration::from_secs(5), start),
            None
        );
    }

    #[test]
    fn wrapped_model_names_grow_hero_connection_and_saved_model_rows() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        let mut first = ctx.run_ui(egui::RawInput::default(), |_| {});
        first.textures_delta.clear();
        let palette = Palette::light();
        let long = "claude-opus-4-5-20251101-extended-thinking-preview";

        let narrow = hero_text(&ctx, 140.0, Language::English, long, "OpenRouter · Ready", palette);
        assert!(
            hero_card_height(&narrow) > HERO_MIN_HEIGHT,
            "a long model label must grow the hero instead of painting below the card"
        );
        let short = hero_text(&ctx, 300.0, Language::English, "GPT-5", "OpenAI · Ready", palette);
        assert_eq!(
            hero_card_height(&short),
            HERO_MIN_HEIGHT,
            "short one-line hero copy keeps the existing card height"
        );

        let text_width = connection_text_width(360.0, true, 76.0);
        assert!(text_width > 0.0);
        let title = layout_text(
            &ctx,
            long,
            FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
            palette.ink,
            text_width,
            Some(19.6),
        );
        let model = layout_text(
            &ctx,
            long,
            FontId::new(13.0, fonts::regular()),
            palette.muted,
            80.0,
            Some(19.5),
        );
        assert!(
            connection_row_height(title.size().y, model.size().y) > 70.0,
            "wrapped connection copy must not overlap the next row"
        );
        assert_eq!(
            connection_text_width(180.0, true, 76.0),
            0.0,
            "no forced 40 px column may push the title under the badge"
        );
        let single_title = layout_text(
            &ctx,
            "OpenRouter",
            FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
            palette.ink,
            text_width,
            Some(19.6),
        );
        let single_model = layout_text(
            &ctx,
            "GPT-5",
            FontId::new(13.0, fonts::regular()),
            palette.muted,
            80.0,
            Some(19.5),
        );
        assert_eq!(
            connection_row_height(single_title.size().y, single_model.size().y),
            70.0
        );

        let saved_title = layout_text(
            &ctx,
            long,
            FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
            palette.ink,
            180.0,
            Some(19.0),
        );
        let saved_details = layout_text(
            &ctx,
            "Anthropic Claude Opus · 200K context · 64K output · efforts none/low/medium/high/xhigh/max",
            FontId::new(12.0, fonts::regular()),
            palette.muted,
            180.0,
            Some(16.5),
        );
        assert!(
            saved_model_row_height(saved_title.size().y, saved_details.size().y) > 64.0,
            "a long saved model id and its limits must grow the row"
        );
        let one_line_title = layout_text(
            &ctx,
            "gpt-5",
            FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
            palette.ink,
            180.0,
            Some(19.0),
        );
        let one_line_details = layout_text(
            &ctx,
            "No extra limits",
            FontId::new(12.0, fonts::regular()),
            palette.muted,
            180.0,
            Some(16.5),
        );
        assert_eq!(
            saved_model_row_height(one_line_title.size().y, one_line_details.size().y),
            64.0
        );
    }
}

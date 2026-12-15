//! 方案 A · 晴空流体 (Fluent Mica) Main Window + Embedded 5-Section Settings View.
//! Hardware-accelerated Direct2D + DirectWrite chrome with seamless RichEdit 4.1 panes.

use crate::core::cloud::PROVIDER_PRESETS;
use crate::core::config::{
    recent_target_language_items, DisplaySettings, InteractionSettings, ModelSettings, Preferences,
    MAX_FONT_SIZE, MAX_SPACING, MIN_FONT_SIZE, MIN_SPACING,
};
use crate::core::glossary::Glossary;
use crate::core::languages::{language_label, TARGET_LANGUAGES};
use crate::core::local_engine::MODEL_FILE;
use crate::core::markdown::has_complex_formula_or_table;
use crate::core::preview_html::build_render_message_json;
use crate::core::prompt::{TranslationTone, POLISH_CHOICES, TONE_CHOICES};
use crate::core::updater::UPDATE_MIRROR_PRESETS;
use crate::core::{APP_VERSION, COMPONENTS, CONTACT_EMAIL, PRODUCT_NAME};
use crate::platform::speech::SPEECH_RATES;
use crate::platform::theme::{
    decorate_window, monitor_at, rgb_to_colorref, scale_px, set_window_border_color, window_dpi,
};
use crate::ui::d2d::{BtnStyle, Canvas, CaptionBtnKind, D2dSurface, HitBox, IconKind};
use crate::ui::dialogs::short_mirror_label;
use crate::ui::palette::{blend_rgb, Palette};
use crate::ui::richedit::{RichEditBox, StreamRevealer};
use crate::ui::webview_preview::{
    build_preview_theme_json_with_bg, detect_webview2_version, AssetResolver, PreviewHostEvent,
    WebViewEnvHub, WebViewPreviewHost, WEBVIEW2_DOWNLOAD_URL,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Instant;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, EndPaint, InvalidateRect,
    RedrawWindow, ScreenToClient, SetBkColor, SetTextColor, FW_NORMAL, HBRUSH, HDC, HFONT, HGDIOBJ,
    PAINTSTRUCT, RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE, RDW_UPDATENOW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::GetSystemMetricsForDpi;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TME_NONCLIENT,
    TRACKMOUSEEVENT, VK_CONTROL, VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, BeginDeferWindowPos, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DeferWindowPos, DestroyMenu, EndDeferWindowPos, GetClientRect, GetSystemMetrics,
    GetWindowPlacement, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, IsWindowVisible,
    IsZoomed, KillTimer,
    LoadCursorW, LoadImageW, RegisterClassExW, SendMessageW, SetCursor, SetForegroundWindow,
    SetTimer, SetWindowPos, SetWindowTextW, ShowWindow, TrackPopupMenuEx, ES_AUTOHSCROLL,
    ES_PASSWORD, HICON, HMENU, HTCAPTION, HTCLIENT, HTMAXBUTTON, HTTOP, HTTOPLEFT, HTTOPRIGHT,
    IDC_ARROW, IDC_HAND, IMAGE_ICON, LR_DEFAULTCOLOR, LR_DEFAULTSIZE, MF_CHECKED, MF_SEPARATOR,
    MF_STRING, MINMAXINFO, NCCALCSIZE_PARAMS, SM_CXICON, SM_CXPADDEDBORDER, SM_CXSIZEFRAME,
    SM_CXSMICON, SM_CYICON, SM_CYSIZEFRAME, SM_CYSMICON, SWP_FRAMECHANGED, SWP_HIDEWINDOW,
    SWP_NOACTIVATE, SWP_NOCOPYBITS, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE,
    SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_TOPALIGN, WA_INACTIVE, WINDOWPLACEMENT, WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE,
    WM_APP, WM_CAPTURECHANGED,
    WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT, WM_DPICHANGED, WM_DROPFILES, WM_ENDSESSION,
    WM_ERASEBKGND, WM_GETMINMAXINFO, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_MOVE, WM_NCCALCSIZE, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP,
    WM_NCMOUSELEAVE, WM_NCMOUSEMOVE, WM_PAINT, WM_QUERYENDSESSION, WM_SETCURSOR, WM_SETFONT,
    WM_SETTINGCHANGE, WM_SIZE, WM_TIMER, WM_WINDOWPOSCHANGED, WNDCLASSEXW, WS_CHILD,
    WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW, WS_TABSTOP,
};

pub const WM_APP_EVENT: u32 = WM_APP + 1;

const ID_CLOUD_URL: u16 = 301;
const ID_CLOUD_MODEL: u16 = 302;
const ID_CLOUD_KEY: u16 = 303;
const EN_SETFOCUS: u16 = 0x0100;
const EN_KILLFOCUS: u16 = 0x0200;
const EN_CHANGE: u16 = 0x0300;
const EM_SETPASSWORDCHAR: u32 = 0x00CC;
const TIMER_MAIN_TOOLTIP: usize = 2001;
const TIMER_MAIN_ANIM: usize = 2002;
const TIMER_PREVIEW_FLUSH: usize = 2003;
const TOOLTIP_DELAY_MS: u32 = 400;
const ANIM_TICK_MS: u32 = 16;
const PREVIEW_STREAM_THROTTLE_MS: u64 = 55;
const HOVER_FADE_SECS: f32 = 0.12;
const TOGGLE_SLIDE_SECS: f32 = 0.16;

const FONT_CHOICES: &[(&str, &str)] = &[
    ("默认（随应用）", ""),
    ("微软雅黑 UI", "Microsoft YaHei UI"),
    ("微软雅黑", "Microsoft YaHei"),
    ("等线", "DengXian"),
    ("宋体", "SimSun"),
    ("黑体", "SimHei"),
    ("楷体", "KaiTi"),
    ("Segoe UI Variable Text", "Segoe UI Variable Text"),
    ("Segoe UI", "Segoe UI"),
    ("Consolas", "Consolas"),
];

const TRAY_LEFT_CLICK_CHOICES: &[(&str, &str)] = &[
    ("open", "打开主窗口"),
    ("screenshot", "截屏翻译"),
    ("ocr_formula", "公式识别"),
    ("pin_screenshot", "截屏贴图"),
    ("spotlight", "聚光灯"),
    ("ocr_only", "截屏识字"),
];

const TRAY_MIDDLE_CLICK_CHOICES: &[(&str, &str)] = &[
    ("screenshot", "截屏翻译"),
    ("ocr_formula", "公式识别"),
    ("pin_screenshot", "截屏贴图"),
    ("spotlight", "聚光灯"),
    ("open", "打开主窗口"),
    ("ocr_only", "截屏识字"),
    ("none", "无操作"),
];

const DOUBLE_TAP_MOD_CHOICES: &[(&str, &str)] = &[
    ("none", "关闭"),
    ("alt", "Alt × 2"),
    ("ctrl", "Ctrl × 2"),
    ("shift", "Shift × 2"),
];

const DOUBLE_TAP_ACTION_CHOICES: &[(&str, &str)] = &[
    ("screenshot", "截屏翻译"),
    ("ocr_formula", "公式识别"),
    ("pin_screenshot", "截屏贴图"),
    ("spotlight", "聚光灯"),
];

const MOUSE_XBUTTON_CHOICES: &[(&str, &str)] = &[
    ("none", "无操作"),
    ("screenshot", "截屏翻译"),
    ("ocr_formula", "公式识别"),
    ("pin_screenshot", "截屏贴图"),
    ("spotlight", "聚光灯"),
];

const INTERACTION_CONTENT_BOTTOM_LOGICAL: f32 = 1248.0;

fn choice_label<'a>(choices: &[(&str, &'a str)], code: &str, fallback: &'a str) -> &'a str {
    choices
        .iter()
        .find(|&&(c, _)| c == code)
        .map(|&(_, lbl)| lbl)
        .unwrap_or(fallback)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSection {
    Model,
    Display,
    Interaction,
    Data,
    About,
}

#[derive(Debug, Clone)]
pub enum MainAction {
    Translate,
    CancelTranslation,
    ChangeTarget(String),
    SelectTone(String),
    Screenshot,
    TranslateDocument(Option<PathBuf>),
    AlignedReading,
    WordCard,
    SpeakTranslation,
    SpeakSource,
    StopSpeech,
    CopyResult,
    ToggleFavourite,
    EditMainSource,
    ClearSource,
    SwapSourceResult,
    BackTranslate,
    PolishText(String),
    TogglePolishDiff,
    CompareReview,
    OpenHistory,
    OpenVocabReview,
    OcrClipboardImage {
        width: i32,
        height: i32,
        bgra: Vec<u8>,
    },
    ModelLoadOrReload,
    ModelUnload,
    SelectProfile(String),
    SaveAsProfile,
    RenameProfile,
    DeleteProfile,
    BrowseLocalModel,
    OpenModelManager,
    SelectBackend(String),
    SelectInferenceDevice(String),
    SaveCloud {
        base_url: String,
        model: String,
        api_key: String,
    },
    TestCloud {
        base_url: String,
        model: String,
        api_key: String,
    },
    FetchCloudModels {
        base_url: String,
        api_key: String,
    },
    EditPrompt,
    EditGlossary,
    UpdateDisplay(DisplaySettings),
    ToggleMarkdownRender,
    ToggleAutoPreviewFormula,
    ToggleResultPreview,
    ToggleSourcePreview,
    PreviewCopyText(String),
    PreviewFallbackHint(String),
    SetThemeMode(String),
    SetSpeechRate(String),
    CheckUpdate,
    OpenAvailableUpdate,
    ToggleAutoCheckUpdates,
    SetUpdateMirror(String),
    EditCustomUpdateMirror,
    EditInteraction,
    ToggleQuickBar,
    ToggleQuickBarAutoHide,
    ResetQuickBarPosition,
    SetTrayLeftClick(String),
    SetTrayMiddleClick(String),
    SetDoubleTapModifier(String),
    SetDoubleTapAction(String),
    SetMouseXButton1Action(String),
    SetMouseXButton2Action(String),
    TogglePopupEnabled,
    ToggleAutoWordCard,
    ToggleStartup,
    ToggleHistoryEnabled,
    ToggleCacheEnabled,
    ToggleTm,
    ClearCache,
    ClearTm,
    SetIdleMinutes(i32),
    SetVisionMode(String),
    SetOcrEngine(String),
    SetOcrLayout(String),
    CopyContactEmail,
    OpenExternal(String),
    OpenLicenses(bool), // false = licenses, true = ocr/licenses
    WindowGeometryChanged {
        x: i32,
        y: i32,
        width_logical: i32,
        height_logical: i32,
        maximized: bool,
    },
    ThemeChanged,
    WindowActivated,
    HideToTray,
    ExitApp,
    SessionEnding,
    DrainAppEvents,
    Timer(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum MainHit {
    WinMinBtn,
    WinMaxBtn,
    WinCloseBtn,
    LangPicker,
    TonePicker,
    AvailableUpdateBadge,
    EnginePill,
    VocabBtn,
    HistoryBtn,
    SettingsBtn,
    PolishBtn,
    SourcePreviewBtn,
    ClearSourceBtn,
    EditSourceBtn,
    SpeakSourceBtn,
    SwapBtn,
    BackTranslateBtn,
    PolishDiffBtn,
    ResultPreviewBtn,
    FavBtn,
    CopyBtn,
    ScreenshotBtn,
    DocTranslateBtn,
    AlignedBtn,
    WordCardBtn,
    CompareBtn,
    SpeakBtn,
    StopSpeakBtn,
    CancelBtn,
    TranslateBtn,
    // Settings rail
    BackBtn,
    NavModel,
    NavDisplay,
    NavInteraction,
    NavData,
    NavAbout,
    ExitBtn,
    // Settings: Model
    ProfilePicker,
    ProfileSaveAs,
    ProfileRename,
    ProfileDelete,
    SegLocal,
    SegCloud,
    BrowseModel,
    ManageModels,
    DevAuto,
    DevCpu,
    ModelLoadBtn,
    ModelUnloadBtn,
    CloudPresetBtn,
    CloudFetchModelsBtn,
    CloudKeyEyeBtn,
    CloudTestBtn,
    CloudSaveBtn,
    EditPromptBtn,
    EditGlossaryBtn,
    // Settings: Display
    FontPicker,
    FontSizeMinus,
    FontSizePlus,
    SpacingMinus,
    SpacingPlus,
    BtnSizeSmall,
    BtnSizeMedium,
    BtnSizeLarge,
    ThemeSystem,
    ThemeLight,
    ThemeDark,
    ToggleMarkdownRender,
    ToggleAutoPreviewFormula,
    DownloadWebView2Btn,
    // Settings: Interaction
    EditRulesBtn,
    ToggleQuickBar,
    ToggleQuickBarAutoHide,
    ResetQuickBarPosBtn,
    TrayLeftClickPicker,
    TrayMiddleClickPicker,
    DoubleTapModPicker,
    DoubleTapActionPicker,
    MouseX1Picker,
    MouseX2Picker,
    TogglePopup,
    ToggleAutoWordCard,
    ToggleStartup,
    // Settings: Data
    ToggleHistory,
    ToggleCache,
    ToggleTm,
    OpenHistoryBtn,
    OpenVocabBtn,
    ClearCacheBtn,
    ClearTmBtn,
    IdlePicker,
    VisionAuto,
    VisionAlways,
    VisionOff,
    OcrEngAuto,
    OcrEngWinrt,
    OcrEngTesseract,
    OcrEngPaddleVl,
    OcrAuto,
    OcrBlock,
    OcrSparse,
    SpeechRate(usize),
    // Settings: About
    CheckUpdateBtn,
    CopyEmailBtn,
    ToggleAutoUpdate,
    MirrorPicker,
    CompSource(usize),
    OpenLicensesBtn,
    OpenOcrLicensesBtn,
    SourceScroll,
    ResultScroll,
    SettingsScroll,
}

pub struct MainViewState {
    pub palette: Palette,
    pub target_code: String,
    pub recent_target_languages: Vec<String>,
    pub model_state: String,      // idle, loading, ready, missing, failed, cloud, cloud_unconfigured
    pub model_pill_label: String, // e.g. "Hy-MT2 1.8B · GPU"
    pub model_detail_name: String,
    pub model_detail_device: String,
    pub result_badge: String,
    pub status_text: String,
    pub status_is_error: bool,
    pub status_is_success: bool,
    pub translating: bool,
    pub has_result: bool,
    pub has_segments: bool,
    pub is_polish_result: bool,
    pub polish_diff_enabled: bool,
    pub result_can_preview: bool,
    pub result_preview_active: bool,
    pub result_has_formula_or_table: bool,
    pub source_preview_active: bool,
    pub source_has_formula_or_table: bool,
    pub webview2_version: Option<String>,
    pub is_favourite: bool,
    pub copied_feedback: bool,
    pub source_chars: usize,
    pub glossary_hits: usize,
    pub vocab_due_count: usize,
    pub tm_entry_count: usize,
    pub settings_open: bool,
    pub section: SettingsSection,
    // Settings snapshot
    pub profiles: Vec<String>,
    pub active_profile: String,
    pub model_settings: ModelSettings,
    pub inference_device: String,
    pub cloud_feedback: String,
    pub cloud_feedback_error: bool,
    pub cloud_testing: bool,
    pub cloud_fetching_models: bool,
    pub checking_update: bool,
    pub available_update: Option<String>,
    pub display: DisplaySettings,
    pub interaction: InteractionSettings,
    pub preferences: Preferences,
    pub glossary: Glossary,
    pub startup_enabled: bool,
}

struct MainInner {
    hwnd: HWND,
    dpi: u32,
    surface: D2dSurface,
    source_box: RichEditBox,
    result_box: RichEditBox,
    result_revealer: StreamRevealer,
    // Inline lazy WebView2 preview hosts (zero overhead until toggled or auto-previewed)
    webview_env_hub: Option<WebViewEnvHub>,
    preview_asset_resolver: Option<AssetResolver>,
    result_preview: Option<WebViewPreviewHost>,
    result_preview_ready: bool,
    result_preview_failed: Option<String>,
    result_raw_text: String,
    result_last_streaming: bool,
    result_last_pushed_raw: String,
    result_last_pushed_streaming: bool,
    result_last_push_at: Option<Instant>,
    result_flush_pending: bool,
    source_preview: Option<WebViewPreviewHost>,
    source_preview_ready: bool,
    source_preview_failed: Option<String>,
    source_last_pushed_raw: String,
    // Native single-line Edit controls shown only inside Settings -> Model -> Cloud
    cloud_url_edit: HWND,
    cloud_model_edit: HWND,
    cloud_key_edit: HWND,
    edit_font: HFONT,
    edit_brush: HBRUSH,
    cloud_edits_synced: bool,
    cloud_key_visible: bool,
    focused_cloud_edit: Option<usize>,
    state: MainViewState,
    hits: Vec<HitBox<MainHit>>,
    hover: Option<MainHit>,
    pressed: Option<MainHit>,
    hover_t: HashMap<MainHit, f32>,
    toggle_t: HashMap<MainHit, f32>,
    anim_running: bool,
    last_anim_tick: Option<Instant>,
    tooltip_ready: bool,
    scroll_drag: Option<(MainHit, D2D_RECT_F)>,
    src_scroll_track: Option<D2D_RECT_F>,
    res_scroll_track: Option<D2D_RECT_F>,
    settings_scroll_y: f32,
    settings_max_scroll: f32,
    settings_scroll_track: Option<D2D_RECT_F>,
    on_action: Option<Box<dyn Fn(MainAction)>>,
}

thread_local! {
    static MAIN_INST: RefCell<Option<MainInner>> = const { RefCell::new(None) };
}

static MAIN_CLASS: OnceLock<()> = OnceLock::new();

pub struct MainWindow {
    hwnd: HWND,
}

impl MainWindow {
    pub fn create<F>(initial: MainViewState, on_action: F) -> Result<Self, String>
    where
        F: Fn(MainAction) + 'static,
    {
        MAIN_CLASS.get_or_init(|| unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            // Resource ID 1 = MAKEINTRESOURCEW(1) (exact address 1, never alignment-derived 2).
            let res_id_1 = PCWSTR(std::ptr::without_provenance::<u16>(1));
            let big_w = GetSystemMetrics(SM_CXICON).max(32);
            let big_h = GetSystemMetrics(SM_CYICON).max(32);
            let sm_w = GetSystemMetrics(SM_CXSMICON).max(16);
            let sm_h = GetSystemMetrics(SM_CYSMICON).max(16);
            let icon_big = LoadImageW(hinst, res_id_1, IMAGE_ICON, big_w, big_h, LR_DEFAULTCOLOR)
                .or_else(|_| LoadImageW(hinst, res_id_1, IMAGE_ICON, 0, 0, LR_DEFAULTSIZE))
                .ok()
                .map(|h| HICON(h.0))
                .unwrap_or_default();
            let icon_sm = LoadImageW(hinst, res_id_1, IMAGE_ICON, sm_w, sm_h, LR_DEFAULTCOLOR)
                .ok()
                .map(|h| HICON(h.0))
                .unwrap_or(icon_big);
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(main_wnd_proc),
                hInstance: hinst.into(),
                hIcon: icon_big,
                hIconSm: icon_sm,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: w!("BluefeatherMainWindow"),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
        });

        let pref = &initial.preferences;
        let mon = match (pref.window_x, pref.window_y) {
            (Some(x), Some(y)) => monitor_at(x, y),
            _ => monitor_at(0, 0),
        };
        let dpi = mon.dpi;
        let w = scale_px(pref.window_width, dpi).min(mon.work.right - mon.work.left - 24);
        let h = scale_px(pref.window_height, dpi).min(mon.work.bottom - mon.work.top - 48);
        let x = pref
            .window_x
            .unwrap_or_else(|| mon.work.left + (mon.work.right - mon.work.left - w) / 2)
            .clamp(mon.work.left, (mon.work.right - w).max(mon.work.left));
        let y = pref
            .window_y
            .unwrap_or_else(|| mon.work.top + (mon.work.bottom - mon.work.top - h) / 3)
            .clamp(mon.work.top, (mon.work.bottom - h).max(mon.work.top));

        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let title_w = HSTRING::from(PRODUCT_NAME);
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BluefeatherMainWindow"),
                &title_w,
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                x,
                y,
                w,
                h,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .map_err(|_| "无法创建主窗口。".to_string())?
        };
        decorate_window(
            hwnd,
            initial.palette.dark,
            Some(initial.palette.header),
            Some(initial.palette.ink),
            false,
            false,
        );
        set_window_border_color(hwnd, Some(initial.palette.border));
        unsafe {
            let margins = MARGINS {
                cxLeftWidth: 0,
                cxRightWidth: 0,
                cyTopHeight: 1,
                cyBottomHeight: 0,
            };
            let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
            let _ = SetWindowPos(
                hwnd,
                HWND::default(),
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            DragAcceptFiles(hwnd, true);
        }

        let pal = initial.palette;
        let disp = &initial.display;
        let source_box = RichEditBox::create_with_scrollbar(
            hwnd,
            101,
            false,
            pal.card,
            pal.ink,
            "",
            12,
            4,
            false,
        )?;
        let result_box = RichEditBox::create_with_scrollbar(
            hwnd,
            102,
            true,
            pal.card_result,
            pal.ink,
            &disp.font_family,
            disp.font_size,
            disp.spacing,
            false,
        )?;

        let edit_font = make_ui_font(dpi, 10);
        let edit_brush = unsafe { CreateSolidBrush(COLORREF(rgb_to_colorref(pal.card))) };
        let make_edit = |id: usize, password: bool| -> HWND {
            let mut st = WS_CHILD.0 | WS_TABSTOP.0 | (ES_AUTOHSCROLL as u32);
            if password {
                st |= ES_PASSWORD as u32;
            }
            let h = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("EDIT"),
                    w!(""),
                    WINDOW_STYLE(st),
                    0,
                    0,
                    10,
                    10,
                    hwnd,
                    HMENU(id as _),
                    hinst,
                    None,
                )
                .unwrap_or_default()
            };
            unsafe {
                SendMessageW(h, WM_SETFONT, WPARAM(edit_font.0 as usize), LPARAM(1));
            }
            h
        };
        let cloud_url_edit = make_edit(ID_CLOUD_URL as usize, false);
        let cloud_model_edit = make_edit(ID_CLOUD_MODEL as usize, false);
        let cloud_key_edit = make_edit(ID_CLOUD_KEY as usize, true);

        let mut inner = MainInner {
            hwnd,
            dpi,
            surface: D2dSurface::new(hwnd),
            source_box,
            result_box,
            result_revealer: StreamRevealer::new(),
            webview_env_hub: None,
            preview_asset_resolver: None,
            result_preview: None,
            result_preview_ready: false,
            result_preview_failed: None,
            result_raw_text: String::new(),
            result_last_streaming: false,
            result_last_pushed_raw: String::new(),
            result_last_pushed_streaming: false,
            result_last_push_at: None,
            result_flush_pending: false,
            source_preview: None,
            source_preview_ready: false,
            source_preview_failed: None,
            source_last_pushed_raw: String::new(),
            cloud_url_edit,
            cloud_model_edit,
            cloud_key_edit,
            edit_font,
            edit_brush,
            cloud_edits_synced: false,
            cloud_key_visible: false,
            focused_cloud_edit: None,
            state: initial,
            hits: Vec::new(),
            hover: None,
            pressed: None,
            hover_t: HashMap::new(),
            toggle_t: HashMap::new(),
            anim_running: false,
            last_anim_tick: None,
            tooltip_ready: false,
            scroll_drag: None,
            src_scroll_track: None,
            res_scroll_track: None,
            settings_scroll_y: 0.0,
            settings_max_scroll: 0.0,
            settings_scroll_track: None,
            on_action: Some(Box::new(on_action)),
        };
        inner.seed_toggle_targets();
        inner.sync_cloud_edits();
        inner.layout();
        MAIN_INST.with(|c| *c.borrow_mut() = Some(inner));
        Ok(Self { hwnd })
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Attach the app's shared lazy WebView2 environment hub and embedded offline asset resolver.
    pub fn attach_webview_runtime(&self, env_hub: WebViewEnvHub, asset_resolver: AssetResolver) {
        MAIN_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(m) = b.as_mut() {
                    m.webview_env_hub = Some(env_hub);
                    m.preview_asset_resolver = Some(asset_resolver);
                }
            }
        });
    }

    /// Cleanly close any lazily-created inline WebView2 preview hosts on application exit.
    pub fn destroy_previews(&self) {
        MAIN_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(m) = b.as_mut() {
                    m.clear_preview_flush_timer();
                    if let Some(mut wv) = m.result_preview.take() {
                        wv.close();
                    }
                    if let Some(mut wv) = m.source_preview.take() {
                        wv.close();
                    }
                    m.result_preview_ready = false;
                    m.source_preview_ready = false;
                    m.state.result_preview_active = false;
                    m.state.source_preview_active = false;
                }
            }
        });
    }

    pub fn is_result_preview_active(&self) -> bool {
        MAIN_INST.with(|c| {
            c.try_borrow()
                .ok()
                .is_some_and(|b| b.as_ref().is_some_and(|m| m.state.result_preview_active))
        })
    }

    pub fn is_source_preview_active(&self) -> bool {
        MAIN_INST.with(|c| {
            c.try_borrow()
                .ok()
                .is_some_and(|b| b.as_ref().is_some_and(|m| m.state.source_preview_active))
        })
    }

    /// Update the verbatim raw Markdown/LaTeX snapshot backing the Result pane's inline Preview.
    /// Throttles WebView2 IPC during streaming (~55 ms) and flushes immediately on completion.
    pub fn set_result_preview_raw(&self, raw: &str, streaming: bool) {
        MAIN_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(m) = b.as_mut() {
                    m.result_raw_text = raw.to_string();
                    m.result_last_streaming = streaming;
                    let has_complex = has_complex_formula_or_table(raw);
                    let changed_flag = m.state.result_has_formula_or_table != has_complex;
                    m.state.result_has_formula_or_table = has_complex;
                    if raw.is_empty() {
                        if m.state.result_preview_active {
                            m.state.result_preview_active = false;
                            m.clear_preview_flush_timer();
                            if let Some(ref mut wv) = m.result_preview {
                                wv.suspend();
                            }
                            m.layout();
                        }
                        m.result_last_pushed_raw.clear();
                        m.result_last_pushed_streaming = false;
                        m.repaint();
                        return;
                    }
                    if m.state.result_preview_active
                        && !m.state.settings_open
                        && m.window_is_visible()
                    {
                        m.push_result_preview(streaming);
                    }
                    if changed_flag {
                        m.repaint();
                    }
                }
            }
        });
    }

    /// Toggle the Result pane between inline WebView2 KaTeX Preview and RichEdit source/Layer 1.
    pub fn set_result_preview_active(&self, active: bool) -> Result<(), String> {
        MAIN_INST.with(|c| {
            let Ok(mut b) = c.try_borrow_mut() else {
                return Ok(());
            };
            let Some(m) = b.as_mut() else {
                return Ok(());
            };
            m.set_result_preview_active_inner(active)
        })
    }

    /// Prepare the Result preview host for a brand-new translation job: hides and clears
    /// stale rendered DOM without calling `TrySuspend`, and optionally pre-warms/resumes
    /// the hidden WebView2 host while OCR/LLM runs so KaTeX renders with zero lag.
    pub fn prepare_result_preview_for_new_job(&self, prewarm: bool) {
        MAIN_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(m) = b.as_mut() {
                    m.state.result_preview_active = false;
                    m.state.result_has_formula_or_table = false;
                    m.result_raw_text.clear();
                    m.result_last_pushed_raw.clear();
                    m.result_last_streaming = false;
                    m.result_last_pushed_streaming = false;
                    m.result_last_push_at = None;
                    m.clear_preview_flush_timer();
                    let can_warm = prewarm && m.window_is_visible() && !m.state.settings_open;
                    if let Some(ref mut wv) = m.result_preview {
                        wv.set_visible(false);
                        wv.clear_content();
                        if can_warm {
                            wv.resume();
                        }
                    } else if can_warm && m.result_preview_failed.is_none() {
                        let _ = m.ensure_result_preview_host();
                    }
                    m.layout();
                    m.repaint();
                }
            }
        });
    }

    /// Toggle the Source pane between inline WebView2 KaTeX Preview and editable RichEdit source.
    pub fn set_source_preview_active(&self, active: bool) -> Result<(), String> {
        MAIN_INST.with(|c| {
            let Ok(mut b) = c.try_borrow_mut() else {
                return Ok(());
            };
            let Some(m) = b.as_mut() else {
                return Ok(());
            };
            m.set_source_preview_active_inner(active)
        })
    }

    pub fn source_hwnd(&self) -> HWND {
        MAIN_INST.with(|c| {
            c.borrow()
                .as_ref()
                .map(|m| m.source_box.hwnd)
                .unwrap_or_default()
        })
    }

    pub fn is_settings_open(&self) -> bool {
        MAIN_INST.with(|c| {
            c.try_borrow()
                .ok()
                .is_some_and(|b| b.as_ref().is_some_and(|m| m.state.settings_open))
        })
    }

    pub fn set_cloud_model_text(&self, model: &str) {
        MAIN_INST.with(|c| {
            if let Ok(b) = c.try_borrow() {
                if let Some(m) = b.as_ref() {
                    set_edit_text(m.cloud_model_edit, model);
                }
            }
        });
    }

    pub fn active_cloud_model_text(&self) -> Option<String> {
        MAIN_INST.with(|c| {
            c.try_borrow().ok().and_then(|b| {
                b.as_ref().and_then(|m| {
                    if !m.state.settings_open
                        || m.state.section != SettingsSection::Model
                        || m.state.model_settings.backend != "cloud"
                    {
                        return None;
                    }
                    Some(get_edit_text(m.cloud_model_edit))
                })
            })
        })
    }

    pub fn open_settings(&self, section: SettingsSection) {
        self.with_state(|s| {
            s.settings_open = true;
            s.section = section;
        });
    }

    pub fn show(&self, maximized: bool) {
        unsafe {
            let _ = ShowWindow(self.hwnd, if maximized { SW_MAXIMIZE } else { SW_RESTORE });
            let _ = SetForegroundWindow(self.hwnd);
        }
        MAIN_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(m) = b.as_mut() {
                    if !m.state.settings_open {
                        m.resume_active_previews();
                    }
                    m.layout();
                }
            }
        });
        self.repaint();
    }

    pub fn show_near(&self, x: i32, y: i32) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetWindowRect(self.hwnd, &mut rc);
        }
        let w = (rc.right - rc.left).max(650);
        let h = (rc.bottom - rc.top).max(380);
        let mon = monitor_at(x, y);
        let nx = (x - w / 3).clamp(mon.work.left + 8, (mon.work.right - w - 8).max(mon.work.left));
        let ny = (y - h / 4).clamp(mon.work.top + 8, (mon.work.bottom - h - 8).max(mon.work.top));
        unsafe {
            let _ = SetWindowPos(self.hwnd, HWND::default(), nx, ny, 0, 0, SWP_NOSIZE | SWP_NOZORDER);
            let _ = ShowWindow(self.hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(self.hwnd);
        }
        MAIN_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(m) = b.as_mut() {
                    if !m.state.settings_open {
                        m.resume_active_previews();
                    }
                    m.layout();
                }
            }
        });
        self.repaint();
    }

    pub fn hide(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        MAIN_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(m) = b.as_mut() {
                    m.clear_tooltip();
                    m.stop_anim();
                    m.suspend_all_previews();
                    m.result_box.finish_fade_immediately();
                    m.hover = None;
                    m.hover_t.clear();
                    m.surface.discard();
                }
            }
        });
    }

    pub fn repaint(&self) {
        unsafe {
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }

    pub fn get_source_text(&self) -> String {
        MAIN_INST.with(|c| {
            c.borrow()
                .as_ref()
                .map(|m| m.source_box.get_text())
                .unwrap_or_default()
        })
    }

    pub fn set_source_text(&self, text: &str) {
        MAIN_INST.with(|c| {
            if let Some(m) = c.borrow_mut().as_mut() {
                m.source_box.set_plain(text);
                m.state.source_chars = text.chars().count();
                m.state.source_has_formula_or_table = has_complex_formula_or_table(text);
                if text.trim().is_empty() {
                    if m.state.source_preview_active {
                        m.state.source_preview_active = false;
                        if let Some(ref mut wv) = m.source_preview {
                            wv.suspend();
                        }
                        m.layout();
                    }
                    m.source_last_pushed_raw.clear();
                } else if m.state.source_preview_active && !m.state.settings_open {
                    m.push_source_preview_now(text);
                }
                m.repaint();
            }
        });
    }

    pub fn set_result_rich(&self, content: &crate::core::rich_text::RichText) {
        MAIN_INST.with(|c| {
            if let Some(m) = c.borrow_mut().as_mut() {
                m.result_revealer.reset();
                m.result_box.clear_fade();
                m.result_box.set_rich_text(content);
                m.state.has_result = !content.text.is_empty();
                m.repaint();
            }
        });
    }

    /// Feed a streaming partial `RichText` snapshot into the 60 FPS smooth revealer +
    /// liquid-ink fade-in engine so tokens glide smoothly instead of popping abruptly.
    pub fn stream_result_rich(&self, partial: &crate::core::rich_text::RichText) {
        MAIN_INST.with(|c| {
            if let Some(m) = c.borrow_mut().as_mut() {
                let first_chunk = !m.result_revealer.is_active();
                if first_chunk {
                    m.result_box.clear_fade();
                    m.result_box.set_plain("");
                }
                m.result_revealer.push_partial(partial);
                if let Some(slice) = m.result_revealer.advance(0.016) {
                    m.result_box.set_rich_text_animated(&slice, 0.0, true);
                }
                m.state.has_result = !partial.text.is_empty();
                m.ensure_anim_running();
                m.repaint();
            }
        });
    }

    /// Finalize a translation into `result_box`: commits 100% of the final text immediately
    /// (for instant Copy/selection) while smoothly sweeping any remaining newly-added characters
    /// from background into crisp ink over ~240ms.
    pub fn finish_result_rich(&self, content: &crate::core::rich_text::RichText) {
        MAIN_INST.with(|c| {
            if let Some(m) = c.borrow_mut().as_mut() {
                let was_streaming = m.result_revealer.is_active();
                if !was_streaming {
                    m.result_box.clear_fade();
                    m.result_box.set_plain("");
                }
                m.result_revealer.finish(content);
                let stagger = if was_streaming { 14.0 } else { 10.0 };
                m.result_box.set_rich_text_animated(content, stagger, false);
                m.state.has_result = !content.text.is_empty();
                if m.result_box.has_active_fade() {
                    m.ensure_anim_running();
                }
                m.repaint();
            }
        });
    }

    pub fn set_result_compact(&self, compact: bool) {
        MAIN_INST.with(|c| {
            if let Some(m) = c.borrow_mut().as_mut() {
                m.result_box.set_compact_spacing(compact);
            }
        });
    }

    pub fn with_state<F>(&self, f: F)
    where
        F: FnOnce(&mut MainViewState),
    {
        MAIN_INST.with(|c| {
            if let Some(m) = c.borrow_mut().as_mut() {
                let prev_dark = m.state.palette.dark;
                let prev_disp = m.state.display.clone();
                let prev_open = m.state.settings_open;
                let prev_sec = m.state.section;
                let prev_profile = m.state.active_profile.clone();
                let prev_backend = m.state.model_settings.backend.clone();
                let prev_cloud = m.state.model_settings.cloud.clone();
                let prev_status_empty = m.state.status_text.is_empty();
                let prev_toggles = toggle_targets(&m.state);
                f(&mut m.state);

                if m.state.palette.dark != prev_dark {
                    decorate_window(
                        m.hwnd,
                        m.state.palette.dark,
                        Some(m.state.palette.header),
                        Some(m.state.palette.ink),
                        false,
                        false,
                    );
                    set_window_border_color(m.hwnd, Some(m.state.palette.border));
                    unsafe {
                        let _ = DeleteObject(HGDIOBJ(m.edit_brush.0));
                        m.edit_brush =
                            CreateSolidBrush(COLORREF(rgb_to_colorref(m.state.palette.card)));
                        for ed in [m.cloud_url_edit, m.cloud_model_edit, m.cloud_key_edit] {
                            let _ = InvalidateRect(ed, None, true);
                        }
                    }
                    m.sync_editors();
                } else if m.state.display != prev_disp {
                    m.sync_editors();
                }

                if m.state.active_profile != prev_profile
                    || (prev_open && !m.state.settings_open)
                {
                    m.reset_cloud_key_visibility();
                }

                if m.state.model_settings.cloud != prev_cloud {
                    m.sync_cloud_edits();
                }

                if m.state.settings_open != prev_open
                    || m.state.section != prev_sec
                    || m.state.model_settings.backend != prev_backend
                {
                    m.clear_tooltip();
                    m.hover = None;
                    m.hover_t.clear();
                    if m.state.settings_open != prev_open || m.state.section != prev_sec {
                        m.seed_toggle_targets();
                    }
                    if prev_open && !m.state.settings_open {
                        m.resume_active_previews();
                    }
                    m.settings_scroll_y = 0.0;
                    m.layout();
                } else if m.state.status_text.is_empty() != prev_status_empty {
                    m.layout();
                }
                if toggle_targets(&m.state) != prev_toggles {
                    m.ensure_anim_running();
                }
                m.repaint();
            }
        });
    }
}

fn make_ui_font(dpi: u32, pt: i32) -> HFONT {
    let h = -((pt as f64) * (dpi as f64) / 72.0).round() as i32;
    unsafe {
        CreateFontW(
            h,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            1,
            0,
            0,
            5,
            0,
            w!("Microsoft YaHei UI"),
        )
    }
}

fn get_edit_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let got = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..got as usize])
    }
}

fn set_edit_text(hwnd: HWND, text: &str) {
    let w = HSTRING::from(text);
    unsafe {
        let _ = SetWindowTextW(hwnd, &w);
    }
}

impl MainInner {
    fn px(&self, logical: i32) -> i32 {
        scale_px(logical, self.dpi)
    }

    fn sync_editors(&mut self) {
        let pal = self.state.palette;
        let code_rgb = if pal.dark { 0x7DD3FC } else { 0x0369A1 };
        self.source_box
            .update_appearance(pal.card, pal.ink, "", 12, 4);
        self.result_box
            .set_semantic_colors(pal.accent_text, pal.muted, code_rgb);
        self.result_box.update_appearance(
            pal.card_result,
            pal.ink,
            &self.state.display.font_family,
            self.state.display.font_size,
            self.state.display.spacing,
        );
        if let Some(ref mut wv) = self.result_preview {
            let theme_json =
                build_preview_theme_json_with_bg(pal, &self.state.display, pal.card_result);
            wv.set_background_color(pal.card_result);
            wv.post_theme_json(theme_json);
        }
        if let Some(ref mut wv) = self.source_preview {
            let theme_json = build_preview_theme_json_with_bg(pal, &self.state.display, pal.card);
            wv.set_background_color(pal.card);
            wv.post_theme_json(theme_json);
        }
    }

    fn window_is_visible(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd).as_bool() }
    }

    fn result_showing_webview(&self) -> bool {
        self.window_is_visible()
            && !self.state.settings_open
            && self.state.result_preview_active
            && self.result_preview_ready
            && self.result_preview_failed.is_none()
            && self.result_preview.is_some()
    }

    fn source_showing_webview(&self) -> bool {
        self.window_is_visible()
            && !self.state.settings_open
            && self.state.source_preview_active
            && self.source_preview_ready
            && self.source_preview_failed.is_none()
            && self.source_preview.is_some()
    }

    fn clear_preview_flush_timer(&mut self) {
        if self.result_flush_pending {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_PREVIEW_FLUSH);
            }
            self.result_flush_pending = false;
        }
    }

    fn compute_card_preview_rects(&self, w: i32, h: i32) -> (RECT, RECT) {
        let topbar_h = self.px(52);
        let footer_h = self.px(54);
        let status_h = if self.state.status_text.is_empty() {
            0
        } else {
            self.px(24)
        };
        let pad_x = self.px(20);
        let pad_y = self.px(14);
        let gap = self.px(16);
        let card_top = topbar_h + pad_y;
        let card_bot = (h - footer_h - status_h - pad_y).max(card_top + self.px(110));
        let card_w = ((w - pad_x * 2 - gap) / 2).max(self.px(200));
        let card_head = self.px(42);
        let card_foot = self.px(34);
        let inset_x = self.px(2).max(1);
        let inset_y = self.px(1).max(1);

        let top = card_top + card_head + inset_y;
        let bottom = (card_bot - card_foot - inset_y).max(top + self.px(28));
        let src_rect = RECT {
            left: pad_x + inset_x,
            top,
            right: (pad_x + card_w - inset_x).max(pad_x + inset_x + self.px(80)),
            bottom,
        };
        let res_left = pad_x + card_w + gap + inset_x;
        let res_rect = RECT {
            left: res_left,
            top,
            right: (w - pad_x - inset_x).max(res_left + self.px(80)),
            bottom,
        };
        (src_rect, res_rect)
    }

    fn current_preview_rects(&self) -> (RECT, RECT) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);
        self.compute_card_preview_rects(w, h)
    }

    fn ensure_result_preview_host(&mut self) -> Result<(), String> {
        if let Some(ref reason) = self.result_preview_failed {
            return Err(reason.clone());
        }
        if self.result_preview.is_some() {
            return Ok(());
        }
        if self.state.webview2_version.is_none() && detect_webview2_version().is_none() {
            let msg = "未检测到 Edge WebView2 运行时，已保持原生轻量渲染（可在设置→显示中下载）。".to_string();
            self.result_preview_failed = Some(msg.clone());
            return Err(msg);
        }
        let (Some(env_hub), Some(resolver)) = (
            self.webview_env_hub.clone(),
            self.preview_asset_resolver.clone(),
        ) else {
            return Err("WebView2 预览组件尚未挂载。".into());
        };
        let (_, res_rect) = self.current_preview_rects();
        let pal = self.state.palette;
        let theme_json =
            build_preview_theme_json_with_bg(pal, &self.state.display, pal.card_result);
        let mut host = WebViewPreviewHost::create(
            &env_hub,
            self.hwnd,
            res_rect,
            pal.card_result,
            resolver,
            move |ev| handle_inline_preview_event(false, ev),
        );
        host.set_visible(false);
        host.post_theme_json(theme_json);
        self.result_preview = Some(host);
        Ok(())
    }

    fn ensure_source_preview_host(&mut self) -> Result<(), String> {
        if let Some(ref reason) = self.source_preview_failed {
            return Err(reason.clone());
        }
        if self.source_preview.is_some() {
            return Ok(());
        }
        if self.state.webview2_version.is_none() && detect_webview2_version().is_none() {
            let msg = "未检测到 Edge WebView2 运行时，已保持原生原文视图（可在设置→显示中下载）。".to_string();
            self.source_preview_failed = Some(msg.clone());
            return Err(msg);
        }
        let (Some(env_hub), Some(resolver)) = (
            self.webview_env_hub.clone(),
            self.preview_asset_resolver.clone(),
        ) else {
            return Err("WebView2 预览组件尚未挂载。".into());
        };
        let (src_rect, _) = self.current_preview_rects();
        let pal = self.state.palette;
        let theme_json = build_preview_theme_json_with_bg(pal, &self.state.display, pal.card);
        let mut host = WebViewPreviewHost::create(
            &env_hub,
            self.hwnd,
            src_rect,
            pal.card,
            resolver,
            move |ev| handle_inline_preview_event(true, ev),
        );
        host.set_visible(false);
        host.post_theme_json(theme_json);
        self.source_preview = Some(host);
        Ok(())
    }

    fn flush_result_preview_now(&mut self) {
        self.clear_preview_flush_timer();
        if self.result_raw_text.is_empty() {
            return;
        }
        let streaming = self.result_last_streaming;
        if self.result_raw_text == self.result_last_pushed_raw
            && streaming == self.result_last_pushed_streaming
        {
            return;
        }
        if let Some(ref mut wv) = self.result_preview {
            let payload = build_render_message_json(&self.result_raw_text, streaming);
            wv.post_render_json(payload);
            self.result_last_pushed_raw = self.result_raw_text.clone();
            self.result_last_pushed_streaming = streaming;
            self.result_last_push_at = Some(Instant::now());
        }
    }

    fn push_result_preview(&mut self, streaming: bool) {
        if self.result_preview.is_none() {
            return;
        }
        if !streaming {
            self.flush_result_preview_now();
            return;
        }
        if self.result_raw_text == self.result_last_pushed_raw
            && self.result_last_pushed_streaming
        {
            return;
        }
        let ready_to_send = self
            .result_last_push_at
            .is_none_or(|t| t.elapsed().as_millis() as u64 >= PREVIEW_STREAM_THROTTLE_MS);
        if ready_to_send {
            self.flush_result_preview_now();
        } else if !self.result_flush_pending {
            self.result_flush_pending = true;
            unsafe {
                let _ = SetTimer(
                    self.hwnd,
                    TIMER_PREVIEW_FLUSH,
                    PREVIEW_STREAM_THROTTLE_MS as u32,
                    None,
                );
            }
        }
    }

    fn push_source_preview_now(&mut self, raw: &str) {
        if raw.is_empty() {
            return;
        }
        if raw == self.source_last_pushed_raw {
            return;
        }
        if let Some(ref mut wv) = self.source_preview {
            let payload = build_render_message_json(raw, false);
            wv.post_render_json(payload);
            self.source_last_pushed_raw = raw.to_string();
        }
    }

    fn set_result_preview_active_inner(&mut self, active: bool) -> Result<(), String> {
        if !active {
            self.state.result_preview_active = false;
            self.clear_preview_flush_timer();
            if let Some(ref mut wv) = self.result_preview {
                wv.suspend();
            }
            self.layout();
            self.repaint();
            return Ok(());
        }
        if !self.state.result_can_preview || self.result_raw_text.is_empty() {
            self.state.result_preview_active = false;
            self.layout();
            self.repaint();
            return Ok(());
        }
        // If hidden in tray or inside Settings, defer WebView2 creation/resume until shown.
        if !self.window_is_visible() || self.state.settings_open {
            if let Some(ref reason) = self.result_preview_failed {
                return Err(reason.clone());
            }
            if self.state.webview2_version.is_none() && detect_webview2_version().is_none() {
                let msg = "未检测到 Edge WebView2 运行时，已保持原生轻量渲染（可在设置→显示中下载）。".to_string();
                self.result_preview_failed = Some(msg.clone());
                return Err(msg);
            }
            self.state.result_preview_active = true;
            return Ok(());
        }
        self.ensure_result_preview_host()?;
        self.state.result_preview_active = true;
        if let Some(ref mut wv) = self.result_preview {
            wv.resume();
        }
        self.flush_result_preview_now();
        self.layout();
        self.repaint();
        Ok(())
    }

    fn set_source_preview_active_inner(&mut self, active: bool) -> Result<(), String> {
        if !active {
            self.state.source_preview_active = false;
            if let Some(ref mut wv) = self.source_preview {
                wv.suspend();
            }
            self.layout();
            self.repaint();
            return Ok(());
        }
        let raw = self.source_box.get_text();
        if raw.trim().is_empty() {
            self.state.source_preview_active = false;
            self.layout();
            self.repaint();
            return Ok(());
        }
        self.ensure_source_preview_host()?;
        self.state.source_preview_active = true;
        if let Some(ref mut wv) = self.source_preview {
            wv.resume();
        }
        self.push_source_preview_now(&raw);
        self.layout();
        self.repaint();
        Ok(())
    }

    fn suspend_all_previews(&mut self) {
        self.clear_preview_flush_timer();
        if let Some(ref mut wv) = self.result_preview {
            wv.suspend();
        }
        if let Some(ref mut wv) = self.source_preview {
            wv.suspend();
        }
    }

    fn resume_active_previews(&mut self) {
        if !self.window_is_visible() || self.state.settings_open {
            return;
        }
        if self.state.result_preview_active && !self.result_raw_text.is_empty() {
            if self.result_preview.is_none() && self.ensure_result_preview_host().is_err() {
                self.state.result_preview_active = false;
            } else {
                if let Some(ref mut wv) = self.result_preview {
                    wv.resume();
                }
                self.flush_result_preview_now();
            }
        }
        if self.state.source_preview_active {
            let raw = self.source_box.get_text();
            if raw.trim().is_empty()
                || (self.source_preview.is_none() && self.ensure_source_preview_host().is_err())
            {
                self.state.source_preview_active = false;
            } else {
                if let Some(ref mut wv) = self.source_preview {
                    wv.resume();
                }
                self.push_source_preview_now(&raw);
            }
        }
    }

    fn notify_preview_window_moved(&self) {
        if let Some(ref wv) = self.result_preview {
            wv.notify_parent_window_position_changed();
        }
        if let Some(ref wv) = self.source_preview {
            wv.notify_parent_window_position_changed();
        }
    }

    fn reset_cloud_key_visibility(&mut self) {
        if self.cloud_key_visible {
            self.cloud_key_visible = false;
            unsafe {
                SendMessageW(
                    self.cloud_key_edit,
                    EM_SETPASSWORDCHAR,
                    WPARAM(0x25CF),
                    LPARAM(0),
                );
                let _ = InvalidateRect(self.cloud_key_edit, None, true);
            }
        }
    }

    fn sync_cloud_edits(&mut self) {
        let c = &self.state.model_settings.cloud;
        set_edit_text(self.cloud_url_edit, &c.base_url);
        set_edit_text(self.cloud_model_edit, &c.model);
        set_edit_text(self.cloud_key_edit, &c.api_key);
        self.cloud_edits_synced = true;
    }

    fn repaint(&self) {
        unsafe {
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }

    fn clear_tooltip(&mut self) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_MAIN_TOOLTIP);
        }
        self.tooltip_ready = false;
    }

    fn seed_toggle_targets(&mut self) {
        self.toggle_t.clear();
        for (id, on) in toggle_targets(&self.state) {
            self.toggle_t.insert(id, if on { 1.0 } else { 0.0 });
        }
    }

    fn ensure_anim_running(&mut self) {
        if let Some(h) = self.hover {
            self.hover_t.entry(h).or_insert(0.0);
        }
        if !self.anim_running {
            self.anim_running = true;
            self.last_anim_tick = Some(Instant::now());
            unsafe {
                let _ = SetTimer(self.hwnd, TIMER_MAIN_ANIM, ANIM_TICK_MS, None);
            }
        }
    }

    fn stop_anim(&mut self) {
        if self.anim_running {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_MAIN_ANIM);
            }
            self.anim_running = false;
        }
        self.last_anim_tick = None;
    }

    fn step_animations(&mut self) {
        let now = Instant::now();
        let dt = self
            .last_anim_tick
            .map(|prev| now.saturating_duration_since(prev).as_secs_f32())
            .unwrap_or(0.016)
            .clamp(0.004, 0.05);
        self.last_anim_tick = Some(now);

        let mut any_moving = false;
        let mut need_chrome_repaint = false;
        let hover_step = dt / HOVER_FADE_SECS;
        if let Some(h) = self.hover {
            self.hover_t.entry(h).or_insert(0.0);
        }
        let mut stale: Vec<MainHit> = Vec::new();
        for (&id, val) in self.hover_t.iter_mut() {
            let target = if self.hover == Some(id) { 1.0 } else { 0.0 };
            if (*val - target).abs() <= hover_step {
                if (*val - target).abs() > f32::EPSILON {
                    need_chrome_repaint = true;
                }
                *val = target;
                if target == 0.0 {
                    stale.push(id);
                }
            } else if *val < target {
                *val = (*val + hover_step).min(1.0);
                any_moving = true;
                need_chrome_repaint = true;
            } else {
                *val = (*val - hover_step).max(0.0);
                any_moving = true;
                need_chrome_repaint = true;
            }
        }
        for id in stale {
            self.hover_t.remove(&id);
        }

        let toggle_step = dt / TOGGLE_SLIDE_SECS;
        for (id, on) in toggle_targets(&self.state) {
            let target = if on { 1.0 } else { 0.0 };
            let val = self.toggle_t.entry(id).or_insert(target);
            if (*val - target).abs() <= toggle_step {
                if (*val - target).abs() > f32::EPSILON {
                    need_chrome_repaint = true;
                }
                *val = target;
            } else if *val < target {
                *val = (*val + toggle_step).min(1.0);
                any_moving = true;
                need_chrome_repaint = true;
            } else {
                *val = (*val - toggle_step).max(0.0);
                any_moving = true;
                need_chrome_repaint = true;
            }
        }

        if self.result_revealer.has_pending() {
            if let Some(slice) = self.result_revealer.advance(dt) {
                self.result_box.set_rich_text_animated(&slice, 0.0, true);
                need_chrome_repaint = true;
            }
            if self.result_revealer.has_pending() {
                any_moving = true;
            }
        }
        if self.result_box.tick_fade() {
            any_moving = true;
        }

        if !any_moving {
            self.stop_anim();
        }
        if need_chrome_repaint {
            self.repaint();
        }
    }

    fn arm_tooltip_for_hover(&mut self) {
        self.clear_tooltip();
        if self.scroll_drag.is_none()
            && self
                .hover
                .is_some_and(|h| main_hit_tooltip(h, &self.state, self.cloud_key_visible).is_some())
        {
            unsafe {
                let _ = SetTimer(self.hwnd, TIMER_MAIN_TOOLTIP, TOOLTIP_DELAY_MS, None);
            }
        }
    }

    fn clamp_settings_scroll(&mut self, w_px: i32, h_px: i32) {
        let sc = (self.dpi as f32 / 96.0).max(0.5);
        let w_log = (w_px as f32) / sc;
        let h_log = (h_px as f32) / sc;
        let content_bottom = settings_content_bottom_logical(&self.state, w_log);
        self.settings_max_scroll = (content_bottom - h_log).max(0.0);
        self.settings_scroll_y = self.settings_scroll_y.clamp(0.0, self.settings_max_scroll);
    }

    fn layout(&mut self) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);

        if !self.state.settings_open {
            self.focused_cloud_edit = None;
            // Hide settings native edits
            for h_ed in [self.cloud_url_edit, self.cloud_model_edit, self.cloud_key_edit] {
                unsafe {
                    let _ = ShowWindow(h_ed, SW_HIDE);
                }
            }
            let topbar_h = self.px(52);
            let footer_h = self.px(54);
            let status_h = if self.state.status_text.is_empty() {
                0
            } else {
                self.px(24)
            };
            let pad_x = self.px(20);
            let pad_y = self.px(14);
            let gap = self.px(16);
            let card_top = topbar_h + pad_y;
            let card_bot = (h - footer_h - status_h - pad_y).max(card_top + self.px(110));
            let card_w = ((w - pad_x * 2 - gap) / 2).max(self.px(200));

            let card_head = self.px(42);
            let card_foot = self.px(34);
            let inner_pad_x = self.px(18);
            let inner_pad_top = self.px(12);
            let inner_pad_bot = self.px(8);

            let left_x = pad_x + inner_pad_x;
            let right_x = pad_x + card_w + gap + inner_pad_x;
            let ed_top = card_top + card_head + inner_pad_top;
            let ed_h = (card_bot - card_foot - inner_pad_bot - ed_top).max(self.px(28));
            let ed_w = (card_w - inner_pad_x * 2).max(self.px(80));

            let (src_wv_rect, res_wv_rect) = self.compute_card_preview_rects(w, h);
            let show_src_wv = self.source_showing_webview();
            let show_res_wv = self.result_showing_webview();

            self.source_box.set_bounds(left_x, ed_top, ed_w, ed_h);
            self.result_box.set_bounds(right_x, ed_top, ed_w, ed_h);
            self.source_box.set_visible(!show_src_wv);
            self.result_box.set_visible(!show_res_wv);

            if let Some(ref mut wv) = self.source_preview {
                wv.set_bounds(src_wv_rect);
                wv.set_visible(show_src_wv);
            }
            if let Some(ref mut wv) = self.result_preview {
                wv.set_bounds(res_wv_rect);
                wv.set_visible(show_res_wv);
            }
        } else {
            self.source_box.set_visible(false);
            self.result_box.set_visible(false);
            self.suspend_all_previews();
            self.clamp_settings_scroll(w, h);
            let show_cloud = self.state.section == SettingsSection::Model
                && self.state.model_settings.backend == "cloud";
            if show_cloud {
                let sc = self.dpi as f32 / 96.0;
                let rail_w = self.px(204);
                let content_x = rail_w + self.px(28);
                let content_w = (w - content_x - self.px(28)).min(self.px(740)).max(self.px(320));
                let shell_left = content_x + self.px(116);
                let field_x = shell_left + self.px(12);
                let field_w = (content_x + content_w - self.px(18) - field_x - self.px(10))
                    .max(self.px(100));
                let field_h = self.px(20);
                let clip_top = self.px(82);
                let clip_bot = h - self.px(6);
                let edits = [self.cloud_url_edit, self.cloud_model_edit, self.cloud_key_edit];
                unsafe {
                    // Atomically reposition all 3 sibling EDITs with SWP_NOCOPYBITS so moving one
                    // over a sibling's previous rect can never BitBlt-smear stale text onto it.
                    let mut hdwp = BeginDeferWindowPos(edits.len() as i32).ok();
                    let mut visible_edits = Vec::with_capacity(edits.len());
                    for (i, ed) in edits.into_iter().enumerate() {
                        let shell_top =
                            ((190.0 + 132.0 + (i as f32) * 44.0 - self.settings_scroll_y) * sc)
                                .round() as i32;
                        let shell_bot = shell_top + self.px(34);
                        let ey = shell_top + self.px(7);
                        let ed_w = if i == 2 {
                            (field_w - self.px(28)).max(self.px(80))
                        } else {
                            field_w
                        };
                        let visible = shell_top >= clip_top && shell_bot <= clip_bot;
                        let flags = if visible {
                            visible_edits.push(ed);
                            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOCOPYBITS | SWP_SHOWWINDOW
                        } else {
                            SWP_NOZORDER
                                | SWP_NOACTIVATE
                                | SWP_NOCOPYBITS
                                | SWP_NOSIZE
                                | SWP_NOMOVE
                                | SWP_HIDEWINDOW
                        };
                        if let Some(dwp) = hdwp {
                            hdwp = DeferWindowPos(
                                dwp,
                                ed,
                                HWND::default(),
                                field_x,
                                ey,
                                ed_w,
                                field_h,
                                flags,
                            )
                            .ok();
                        } else {
                            let _ = SetWindowPos(
                                ed,
                                HWND::default(),
                                field_x,
                                ey,
                                ed_w,
                                field_h,
                                flags,
                            );
                        }
                    }
                    if let Some(dwp) = hdwp {
                        let _ = EndDeferWindowPos(dwp);
                    }
                    for ed in visible_edits {
                        let _ = InvalidateRect(ed, None, true);
                    }
                }
            } else {
                self.focused_cloud_edit = None;
                for h_ed in [self.cloud_url_edit, self.cloud_model_edit, self.cloud_key_edit] {
                    unsafe {
                        let _ = ShowWindow(h_ed, SW_HIDE);
                    }
                }
            }
        }
    }

    fn paint(&mut self, hdc: HDC) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let w = (rc.right - rc.left) as f32;
        let h = (rc.bottom - rc.top) as f32;
        let sc = self.dpi as f32 / 96.0;
        let dpi = self.dpi;
        let hover = self.hover;
        let pressed = self.pressed;
        let is_maximized = unsafe { IsZoomed(self.hwnd).as_bool() };
        let tooltip_ready = self.tooltip_ready;
        let cloud_key_visible = self.cloud_key_visible;
        let focused_cloud_edit = self.focused_cloud_edit;

        let src_scroll = if !self.state.settings_open && !self.source_showing_webview() {
            self.source_box.scroll_state()
        } else {
            None
        };
        let res_scroll = if !self.state.settings_open && !self.result_showing_webview() {
            self.result_box.scroll_state()
        } else {
            None
        };
        let mut next_src_tr: Option<D2D_RECT_F> = None;
        let mut next_res_tr: Option<D2D_RECT_F> = None;
        let mut next_set_tr: Option<D2D_RECT_F> = None;
        let mut new_hits: Vec<HitBox<MainHit>> = Vec::new();
        if self.state.settings_open {
            self.clamp_settings_scroll(rc.right - rc.left, rc.bottom - rc.top);
        }
        let set_scroll_y = self.settings_scroll_y;
        let set_max_scroll = self.settings_max_scroll;
        let hover_t = &self.hover_t;
        let toggle_t = &self.toggle_t;
        let st = &self.state;
        let pal = st.palette;

        self.surface.paint_hdc(hdc, |c: &mut Canvas<'_>| {
            c.clear(pal.canvas);
            if !st.settings_open {
                paint_translation_view(
                    c,
                    w,
                    h,
                    sc,
                    dpi,
                    st,
                    hover,
                    pressed,
                    hover_t,
                    is_maximized,
                    &mut new_hits,
                );
                let topbar_h = 52.0 * sc;
                let footer_h = 54.0 * sc;
                let status_h = if st.status_text.is_empty() { 0.0 } else { 24.0 * sc };
                let pad_x = 20.0 * sc;
                let pad_y = 14.0 * sc;
                let gap = 16.0 * sc;
                let card_top = topbar_h + pad_y;
                let card_bot = (h - footer_h - status_h - pad_y).max(card_top + 110.0 * sc);
                let card_w = ((w - pad_x * 2.0 - gap) * 0.5).max(200.0 * sc);
                let ed_top = card_top + 54.0 * sc;
                let ed_bot = (card_bot - 42.0 * sc).max(ed_top + 24.0 * sc);
                if let Some(ss) = src_scroll {
                    let tr = D2D_RECT_F {
                        left: pad_x + card_w - 12.0 * sc,
                        top: ed_top,
                        right: pad_x + card_w - 2.0 * sc,
                        bottom: ed_bot,
                    };
                    c.draw_fluent_scrollbar(
                        tr,
                        ss.ratio_top,
                        ss.ratio_size,
                        hover == Some(MainHit::SourceScroll),
                        pressed == Some(MainHit::SourceScroll),
                        sc,
                        &pal,
                    );
                    next_src_tr = Some(tr);
                    new_hits.push(HitBox {
                        id: MainHit::SourceScroll,
                        rect: tr,
                        enabled: true,
                    });
                }
                if let Some(rs) = res_scroll {
                    let tr = D2D_RECT_F {
                        left: w - pad_x - 12.0 * sc,
                        top: ed_top,
                        right: w - pad_x - 2.0 * sc,
                        bottom: ed_bot,
                    };
                    c.draw_fluent_scrollbar(
                        tr,
                        rs.ratio_top,
                        rs.ratio_size,
                        hover == Some(MainHit::ResultScroll),
                        pressed == Some(MainHit::ResultScroll),
                        sc,
                        &pal,
                    );
                    next_res_tr = Some(tr);
                    new_hits.push(HitBox {
                        id: MainHit::ResultScroll,
                        rect: tr,
                        enabled: true,
                    });
                }
            } else {
                paint_settings_view(
                    c,
                    w,
                    h,
                    sc,
                    dpi,
                    st,
                    hover,
                    pressed,
                    hover_t,
                    toggle_t,
                    is_maximized,
                    set_scroll_y,
                    focused_cloud_edit,
                    cloud_key_visible,
                    &mut new_hits,
                );
                if set_max_scroll > 1.0 {
                    let tr = D2D_RECT_F {
                        left: w - 12.0 * sc,
                        top: 88.0 * sc,
                        right: w - 2.0 * sc,
                        bottom: (h - 12.0 * sc).max(112.0 * sc),
                    };
                    let view_h = ((h / sc) - 81.0).max(60.0);
                    let content_h =
                        (settings_content_bottom_logical(st, w / sc.max(0.5)) - 81.0).max(view_h);
                    let ratio_size = (view_h / content_h).clamp(0.14, 0.92);
                    let ratio_top = (set_scroll_y / set_max_scroll).clamp(0.0, 1.0);
                    c.draw_fluent_scrollbar(
                        tr,
                        ratio_top,
                        ratio_size,
                        hover == Some(MainHit::SettingsScroll),
                        pressed == Some(MainHit::SettingsScroll),
                        sc,
                        &pal,
                    );
                    next_set_tr = Some(tr);
                    new_hits.push(HitBox {
                        id: MainHit::SettingsScroll,
                        rect: tr,
                        enabled: true,
                    });
                }
            }

            // Paint lightweight Fluent tooltip pill last (after Settings pop_clip) so it is never clipped.
            if tooltip_ready {
                if let Some(hov) = hover {
                    if let Some(tip) = main_hit_tooltip(hov, st, cloud_key_visible) {
                        if let Some(hb) = new_hits.iter().find(|hb| hb.id == hov && hb.enabled) {
                            // Card header micro-buttons sit just above WS_CLIPCHILDREN RichEdit boxes;
                            // bound their tooltip above ed_top so it flips upward into pure D2D chrome.
                            let max_bottom = if !st.settings_open
                                && matches!(
                                    hov,
                                    MainHit::PolishBtn
                                        | MainHit::SourcePreviewBtn
                                        | MainHit::ClearSourceBtn
                                        | MainHit::EditSourceBtn
                                        | MainHit::SpeakSourceBtn
                                        | MainHit::SwapBtn
                                        | MainHit::BackTranslateBtn
                                        | MainHit::PolishDiffBtn
                                        | MainHit::ResultPreviewBtn
                                        | MainHit::FavBtn
                                        | MainHit::CopyBtn
                                ) {
                                (52.0 + 14.0 + 54.0) * sc
                            } else {
                                h
                            };
                            let tip_bounds = D2D_RECT_F {
                                left: 0.0,
                                top: 0.0,
                                right: w,
                                bottom: max_bottom,
                            };
                            c.draw_tooltip_pill(hb.rect, tip_bounds, tip, sc, &pal);
                        }
                    }
                }
            }
        });

        self.src_scroll_track = next_src_tr;
        self.res_scroll_track = next_res_tr;
        self.settings_scroll_track = next_set_tr;
        self.hits = new_hits;
    }

    fn hit_test(&self, x: f32, y: f32) -> Option<MainHit> {
        self.hits
            .iter()
            .rev()
            .find(|hb| hb.contains(x, y))
            .map(|hb| hb.id)
    }

}

fn show_popup_menu_hwnd(hwnd: HWND, anchor: D2D_RECT_F, items: &[(String, bool)]) -> Option<usize> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        for (i, (label, checked)) in items.iter().enumerate() {
            if label == "---" {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            } else {
                let wlabel = HSTRING::from(label.as_str());
                let flags = if *checked {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                let _ = AppendMenuW(menu, flags, i + 1, &wlabel);
            }
        }
        let mut pt = POINT {
            x: anchor.left as i32,
            y: anchor.bottom as i32 + 2,
        };
        let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN).0,
            pt.x,
            pt.y,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        if cmd.0 > 0 {
            Some((cmd.0 as usize) - 1)
        } else {
            None
        }
    }
}

fn toggle_targets(st: &MainViewState) -> [(MainHit, bool); 11] {
    [
        (MainHit::ToggleQuickBar, st.preferences.quick_bar_enabled),
        (
            MainHit::ToggleQuickBarAutoHide,
            st.preferences.quick_bar_auto_hide,
        ),
        (MainHit::TogglePopup, st.preferences.popup_enabled),
        (
            MainHit::ToggleAutoWordCard,
            st.preferences.auto_word_card_on_single_word,
        ),
        (MainHit::ToggleStartup, st.startup_enabled),
        (MainHit::ToggleHistory, st.preferences.history_enabled),
        (MainHit::ToggleCache, st.preferences.cache_enabled),
        (MainHit::ToggleTm, st.preferences.tm_enabled),
        (
            MainHit::ToggleMarkdownRender,
            st.preferences.markdown_render_enabled,
        ),
        (
            MainHit::ToggleAutoPreviewFormula,
            st.preferences.auto_preview_formula,
        ),
        (MainHit::ToggleAutoUpdate, st.preferences.auto_check_updates),
    ]
}

fn hover_fade(hover_t: &HashMap<MainHit, f32>, hover: Option<MainHit>, id: MainHit) -> f32 {
    hover_t
        .get(&id)
        .copied()
        .unwrap_or(if hover == Some(id) { 1.0 } else { 0.0 })
}

fn toggle_eased(toggle_t: &HashMap<MainHit, f32>, id: MainHit, on: bool) -> f32 {
    let u = toggle_t
        .get(&id)
        .copied()
        .unwrap_or(if on { 1.0 } else { 0.0 })
        .clamp(0.0, 1.0);
    u * u * (3.0 - 2.0 * u)
}

#[allow(clippy::too_many_arguments)]
fn paint_caption_buttons(
    c: &Canvas<'_>,
    w: f32,
    top_y: f32,
    sc: f32,
    is_maximized: bool,
    hover: Option<MainHit>,
    pressed: Option<MainHit>,
    hover_t: &HashMap<MainHit, f32>,
    pal: &Palette,
    hits: &mut Vec<HitBox<MainHit>>,
) -> f32 {
    let bw = 34.0 * sc;
    let bh = 28.0 * sc;
    let gap = 2.0 * sc;
    let close_r = D2D_RECT_F {
        left: w - 10.0 * sc - bw,
        top: top_y,
        right: w - 10.0 * sc,
        bottom: top_y + bh,
    };
    let max_r = D2D_RECT_F {
        left: close_r.left - gap - bw,
        top: top_y,
        right: close_r.left - gap,
        bottom: top_y + bh,
    };
    let min_r = D2D_RECT_F {
        left: max_r.left - gap - bw,
        top: top_y,
        right: max_r.left - gap,
        bottom: top_y + bh,
    };
    c.draw_caption_button(
        min_r,
        CaptionBtnKind::Minimize,
        hover_fade(hover_t, hover, MainHit::WinMinBtn),
        pressed == Some(MainHit::WinMinBtn),
        sc,
        pal,
    );
    c.draw_caption_button(
        max_r,
        if is_maximized {
            CaptionBtnKind::Restore
        } else {
            CaptionBtnKind::Maximize
        },
        hover_fade(hover_t, hover, MainHit::WinMaxBtn),
        pressed == Some(MainHit::WinMaxBtn),
        sc,
        pal,
    );
    c.draw_caption_button(
        close_r,
        CaptionBtnKind::Close,
        hover_fade(hover_t, hover, MainHit::WinCloseBtn),
        pressed == Some(MainHit::WinCloseBtn),
        sc,
        pal,
    );
    hits.push(HitBox {
        id: MainHit::WinMinBtn,
        rect: min_r,
        enabled: true,
    });
    hits.push(HitBox {
        id: MainHit::WinMaxBtn,
        rect: max_r,
        enabled: true,
    });
    hits.push(HitBox {
        id: MainHit::WinCloseBtn,
        rect: close_r,
        enabled: true,
    });
    min_r.left
}

// ---------------------------------------------------------------------------
// Apple Craft · Main Translation View Painting (Unified Titlebar + Borderless)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn paint_translation_view(
    c: &mut Canvas<'_>,
    w: f32,
    h: f32,
    sc: f32,
    dpi: u32,
    st: &MainViewState,
    hover: Option<MainHit>,
    pressed: Option<MainHit>,
    hover_t: &HashMap<MainHit, f32>,
    is_maximized: bool,
    hits: &mut Vec<HitBox<MainHit>>,
) {
    let pal = st.palette;
    let topbar_h = 52.0 * sc;
    let footer_h = 54.0 * sc;
    let status_h = if st.status_text.is_empty() { 0.0 } else { 24.0 * sc };
    let hairline_rgb = if pal.dark { 0xFFFFFF } else { 0x000000 };
    let hairline_alpha = if pal.dark { 0.065 } else { 0.06 };
    let ht = |id: MainHit| hover_fade(hover_t, hover, id);

    // 1. Unified 52px Single-Row Titlebar + Toolbar
    c.fill_rect(
        D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: w,
            bottom: topbar_h,
        },
        pal.header,
        1.0,
    );
    c.draw_line(0.0, topbar_h, w, topbar_h, hairline_rgb, hairline_alpha, 1.0);

    // Brand feather emblem (clean macOS/Apple craft: icon only, no duplicate titlebar text)
    let logo_sz = 26.0 * sc;
    let logo_r = D2D_RECT_F {
        left: 20.0 * sc,
        top: (topbar_h - logo_sz) * 0.5,
        right: 20.0 * sc + logo_sz,
        bottom: (topbar_h + logo_sz) * 0.5,
    };
    c.draw_brand_logo(logo_r);
    let div_x = logo_r.right + 12.0 * sc;
    c.draw_line(
        div_x,
        16.0 * sc,
        div_x,
        topbar_h - 16.0 * sc,
        hairline_rgb,
        0.09,
        1.0,
    );

    // Language selector pill: `自动检测 → 简体中文 ▾`
    let lang_label = language_label(&st.target_code).unwrap_or("简体中文");
    let lang_txt = format!("自动检测  →  {lang_label}");
    let lang_w = ((lang_txt.chars().count() as f32) * 9.5 + 46.0).clamp(146.0, 224.0) * sc;
    let lang_r = D2D_RECT_F {
        left: div_x + 12.0 * sc,
        top: (topbar_h - 30.0 * sc) * 0.5,
        right: div_x + 12.0 * sc + lang_w,
        bottom: (topbar_h + 30.0 * sc) * 0.5,
    };
    let lang_ht = ht(MainHit::LangPicker);
    let lang_bg = if pressed == Some(MainHit::LangPicker) {
        pal.pressed
    } else {
        blend_rgb(pal.card, pal.hover, lang_ht)
    };
    if !pal.dark {
        let sh = D2D_RECT_F {
            left: lang_r.left,
            top: lang_r.top + 1.0 * sc,
            right: lang_r.right,
            bottom: lang_r.bottom + 1.5 * sc,
        };
        c.fill_round_rect(sh, 9.0 * sc, 0x000000, 0.04);
    }
    c.fill_round_rect(lang_r, 9.0 * sc, lang_bg, 1.0);
    c.stroke_round_rect(
        lang_r,
        9.0 * sc,
        if pal.dark { 0xFFFFFF } else { 0x000000 },
        if pal.dark { 0.09 } else { 0.075 },
        1.0,
    );
    c.draw_text(
        &lang_txt,
        D2D_RECT_F {
            left: lang_r.left + 12.0 * sc,
            top: lang_r.top,
            right: lang_r.right - 24.0 * sc,
            bottom: lang_r.bottom,
        },
        12.5 * sc,
        1,
        0,
        pal.ink,
        false,
    );
    c.draw_icon(
        IconKind::Chevron,
        D2D_RECT_F {
            left: lang_r.right - 22.0 * sc,
            top: lang_r.top + 8.0 * sc,
            right: lang_r.right - 8.0 * sc,
            bottom: lang_r.bottom - 8.0 * sc,
        },
        pal.muted,
    );
    hits.push(HitBox {
        id: MainHit::LangPicker,
        rect: lang_r,
        enabled: true,
    });

    // Tone / style selector pill (`标准直译 ▾` / `学术论文 ▾` ...)
    let tone = TranslationTone::from_code(&st.preferences.tone);
    let tone_active = tone != TranslationTone::Standard;
    let tone_txt = tone.label();
    let tone_w = ((tone_txt.chars().count() as f32) * 12.0 + 36.0).clamp(84.0, 118.0) * sc;
    let tone_r = D2D_RECT_F {
        left: lang_r.right + 8.0 * sc,
        top: (topbar_h - 30.0 * sc) * 0.5,
        right: lang_r.right + 8.0 * sc + tone_w,
        bottom: (topbar_h + 30.0 * sc) * 0.5,
    };
    let tone_ht = ht(MainHit::TonePicker);
    let tone_bg = if pressed == Some(MainHit::TonePicker) {
        pal.pressed
    } else if tone_active {
        blend_rgb(pal.accent_soft, pal.hover, tone_ht * 0.5)
    } else {
        blend_rgb(pal.card, pal.hover, tone_ht)
    };
    let tone_fg = if tone_active { pal.accent_text } else { pal.ink };
    if !pal.dark && !tone_active {
        let sh = D2D_RECT_F {
            left: tone_r.left,
            top: tone_r.top + 1.0 * sc,
            right: tone_r.right,
            bottom: tone_r.bottom + 1.5 * sc,
        };
        c.fill_round_rect(sh, 9.0 * sc, 0x000000, 0.04);
    }
    c.fill_round_rect(tone_r, 9.0 * sc, tone_bg, 1.0);
    if tone_active {
        c.stroke_round_rect(tone_r, 9.0 * sc, pal.border_accent, 0.7, 1.0);
    } else {
        c.stroke_round_rect(
            tone_r,
            9.0 * sc,
            if pal.dark { 0xFFFFFF } else { 0x000000 },
            if pal.dark { 0.09 } else { 0.075 },
            1.0,
        );
    }
    c.draw_text(
        tone_txt,
        D2D_RECT_F {
            left: tone_r.left + 10.0 * sc,
            top: tone_r.top,
            right: tone_r.right - 22.0 * sc,
            bottom: tone_r.bottom,
        },
        12.0 * sc,
        1,
        0,
        tone_fg,
        false,
    );
    c.draw_icon(
        IconKind::Chevron,
        D2D_RECT_F {
            left: tone_r.right - 20.0 * sc,
            top: tone_r.top + 8.0 * sc,
            right: tone_r.right - 7.0 * sc,
            bottom: tone_r.bottom - 8.0 * sc,
        },
        if tone_active { pal.accent_text } else { pal.muted },
    );
    hits.push(HitBox {
        id: MainHit::TonePicker,
        rect: tone_r,
        enabled: true,
    });

    // Right side of Unified Titlebar: integrated `— □ ×` + hairline + borderless icons + Engine Pill
    let cap_left = paint_caption_buttons(
        c,
        w,
        12.0 * sc,
        sc,
        is_maximized,
        hover,
        pressed,
        hover_t,
        &pal,
        hits,
    );
    let cap_div_x = cap_left - 8.0 * sc;
    c.draw_line(
        cap_div_x,
        17.0 * sc,
        cap_div_x,
        topbar_h - 17.0 * sc,
        hairline_rgb,
        0.10,
        1.0,
    );

    let ico_sz = 30.0 * sc;
    let ico_y = (topbar_h - ico_sz) * 0.5;
    let set_r = D2D_RECT_F {
        left: cap_div_x - 8.0 * sc - ico_sz,
        top: ico_y,
        right: cap_div_x - 8.0 * sc,
        bottom: ico_y + ico_sz,
    };
    c.draw_pill_button_fade(
        set_r,
        "",
        Some(IconKind::Settings),
        BtnStyle::Borderless,
        ht(MainHit::SettingsBtn),
        pressed == Some(MainHit::SettingsBtn),
        false,
        dpi,
        &pal,
    );
    if st.available_update.is_some() {
        c.fill_circle(
            set_r.right - 6.0 * sc,
            set_r.top + 6.0 * sc,
            3.3 * sc,
            pal.accent,
            1.0,
        );
    }
    hits.push(HitBox {
        id: MainHit::SettingsBtn,
        rect: set_r,
        enabled: true,
    });

    let hist_r = D2D_RECT_F {
        left: set_r.left - 4.0 * sc - ico_sz,
        top: ico_y,
        right: set_r.left - 4.0 * sc,
        bottom: ico_y + ico_sz,
    };
    c.draw_pill_button_fade(
        hist_r,
        "",
        Some(IconKind::History),
        BtnStyle::Borderless,
        ht(MainHit::HistoryBtn),
        pressed == Some(MainHit::HistoryBtn),
        false,
        dpi,
        &pal,
    );
    hits.push(HitBox {
        id: MainHit::HistoryBtn,
        rect: hist_r,
        enabled: true,
    });

    let (vocab_lbl, vocab_w, vocab_style) = if st.vocab_due_count > 0 {
        let lbl = if w >= 760.0 * sc {
            format!("生词本 · {}", st.vocab_due_count)
        } else {
            format!("· {}", st.vocab_due_count)
        };
        let vw = ((lbl.chars().count() as f32) * 8.6 + 34.0).clamp(52.0, 126.0) * sc;
        (lbl, vw, BtnStyle::SoftAccent)
    } else {
        (String::new(), ico_sz, BtnStyle::Borderless)
    };
    let vocab_r = D2D_RECT_F {
        left: hist_r.left - 4.0 * sc - vocab_w,
        top: ico_y,
        right: hist_r.left - 4.0 * sc,
        bottom: ico_y + ico_sz,
    };
    c.draw_pill_button_fade(
        vocab_r,
        &vocab_lbl,
        Some(IconKind::Book),
        vocab_style,
        ht(MainHit::VocabBtn),
        pressed == Some(MainHit::VocabBtn),
        false,
        dpi,
        &pal,
    );
    hits.push(HitBox {
        id: MainHit::VocabBtn,
        rect: vocab_r,
        enabled: true,
    });

    // Optional Update Available Pill + Engine Status Pill
    let mut right_edge = vocab_r.left - 10.0 * sc;
    if let Some(ref ver) = st.available_update {
        let upd_lbl = format!("新版 v{ver}");
        let upd_w = ((upd_lbl.chars().count() as f32) * 8.2 + 24.0).clamp(76.0, 114.0) * sc;
        if right_edge - upd_w - 8.0 * sc - 120.0 * sc > tone_r.right + 10.0 * sc {
            let upd_r = D2D_RECT_F {
                left: right_edge - upd_w,
                top: (topbar_h - 28.0 * sc) * 0.5,
                right: right_edge,
                bottom: (topbar_h + 28.0 * sc) * 0.5,
            };
            c.draw_pill_button_fade(
                upd_r,
                &upd_lbl,
                None,
                BtnStyle::SoftAccent,
                ht(MainHit::AvailableUpdateBadge),
                pressed == Some(MainHit::AvailableUpdateBadge),
                false,
                dpi,
                &pal,
            );
            hits.push(HitBox {
                id: MainHit::AvailableUpdateBadge,
                rect: upd_r,
                enabled: true,
            });
            right_edge = upd_r.left - 8.0 * sc;
        }
    }

    // Engine Status Pill: crisp neutral capsule with luminous live status dot
    let eng_w = ((st.model_pill_label.chars().count() as f32) * 8.0 + 52.0).clamp(124.0, 232.0) * sc;
    let eng_r = D2D_RECT_F {
        left: (right_edge - eng_w).max(tone_r.right + 10.0 * sc),
        top: (topbar_h - 30.0 * sc) * 0.5,
        right: right_edge,
        bottom: (topbar_h + 30.0 * sc) * 0.5,
    };
    if eng_r.right - eng_r.left > 86.0 * sc {
        let eng_ht = ht(MainHit::EnginePill);
        let eng_bg = if pressed == Some(MainHit::EnginePill) {
            pal.pressed
        } else {
            blend_rgb(pal.card, pal.hover, eng_ht)
        };
        let rad = (eng_r.bottom - eng_r.top) * 0.5;
        if !pal.dark {
            let sh = D2D_RECT_F {
                left: eng_r.left,
                top: eng_r.top + 1.0 * sc,
                right: eng_r.right,
                bottom: eng_r.bottom + 1.5 * sc,
            };
            c.fill_round_rect(sh, rad, 0x000000, 0.04);
        }
        c.fill_round_rect(eng_r, rad, eng_bg, 1.0);
        c.stroke_round_rect(
            eng_r,
            rad,
            if pal.dark { 0xFFFFFF } else { 0x000000 },
            if pal.dark { 0.09 } else { 0.075 },
            1.0,
        );
        let dot_color = match st.model_state.as_str() {
            "ready" | "cloud" => pal.success,
            "missing" | "failed" => pal.error,
            _ => pal.muted,
        };
        let dot_cx = eng_r.left + 14.0 * sc;
        let dot_cy = (eng_r.top + eng_r.bottom) * 0.5;
        c.fill_circle(dot_cx, dot_cy, 6.0 * sc, dot_color, 0.20);
        c.fill_circle(dot_cx, dot_cy, 3.2 * sc, dot_color, 1.0);
        c.draw_text(
            &st.model_pill_label,
            D2D_RECT_F {
                left: dot_cx + 9.0 * sc,
                top: eng_r.top,
                right: eng_r.right - 22.0 * sc,
                bottom: eng_r.bottom,
            },
            12.0 * sc,
            1,
            0,
            pal.ink,
            false,
        );
        c.draw_icon(
            IconKind::Chevron,
            D2D_RECT_F {
                left: eng_r.right - 20.0 * sc,
                top: eng_r.top + 8.0 * sc,
                right: eng_r.right - 7.0 * sc,
                bottom: eng_r.bottom - 8.0 * sc,
            },
            pal.muted,
        );
        hits.push(HitBox {
            id: MainHit::EnginePill,
            rect: eng_r,
            enabled: true,
        });
    }

    // 2. Dual Floating Cards Workspace (Apple 14px radius, generous 18px inner typography grid)
    let pad_x = 20.0 * sc;
    let pad_y = 14.0 * sc;
    let gap = 16.0 * sc;
    let card_top = topbar_h + pad_y;
    let card_bot = (h - footer_h - status_h - pad_y).max(card_top + 110.0 * sc);
    let card_w = ((w - pad_x * 2.0 - gap) * 0.5).max(200.0 * sc);
    let card_rad = 14.0 * sc;
    let head_h = 42.0 * sc;
    let foot_h = 34.0 * sc;

    // Left Card: Source (`原文`)
    let left_card = D2D_RECT_F {
        left: pad_x,
        top: card_top,
        right: pad_x + card_w,
        bottom: card_bot,
    };
    c.draw_card(left_card, card_rad, pal.card, pal.border, pal.dark);
    c.draw_line(
        left_card.left + 18.0 * sc,
        left_card.top + head_h,
        left_card.right - 18.0 * sc,
        left_card.top + head_h,
        hairline_rgb,
        hairline_alpha,
        1.0,
    );
    c.draw_text(
        "原文",
        D2D_RECT_F {
            left: left_card.left + 18.0 * sc,
            top: left_card.top,
            right: left_card.left + 84.0 * sc,
            bottom: left_card.top + head_h,
        },
        12.5 * sc,
        1,
        0,
        pal.muted,
        false,
    );

    // Source header borderless micro-buttons: `润色 ▾` + `清空` + `校正原文` + `朗读` icon
    let mb_h = 26.0 * sc;
    let mb_y = left_card.top + (head_h - mb_h) * 0.5;
    let spk_src_r = D2D_RECT_F {
        left: left_card.right - 14.0 * sc - 26.0 * sc,
        top: mb_y,
        right: left_card.right - 14.0 * sc,
        bottom: mb_y + mb_h,
    };
    c.draw_pill_button_fade(
        spk_src_r,
        "",
        Some(IconKind::Speaker),
        BtnStyle::Borderless,
        ht(MainHit::SpeakSourceBtn),
        pressed == Some(MainHit::SpeakSourceBtn),
        st.source_chars == 0,
        dpi,
        &pal,
    );
    hits.push(HitBox {
        id: MainHit::SpeakSourceBtn,
        rect: spk_src_r,
        enabled: st.source_chars > 0,
    });

    let narrow_card = card_w < 335.0 * sc;
    let edit_w = if narrow_card { 56.0 * sc } else { 80.0 * sc };
    let edit_src_r = D2D_RECT_F {
        left: spk_src_r.left - 3.0 * sc - edit_w,
        top: mb_y,
        right: spk_src_r.left - 3.0 * sc,
        bottom: mb_y + mb_h,
    };
    c.draw_pill_button_fade(
        edit_src_r,
        if narrow_card { "校正" } else { "校正原文" },
        Some(IconKind::Wand),
        BtnStyle::Borderless,
        ht(MainHit::EditSourceBtn),
        pressed == Some(MainHit::EditSourceBtn),
        false,
        dpi,
        &pal,
    );
    hits.push(HitBox {
        id: MainHit::EditSourceBtn,
        rect: edit_src_r,
        enabled: true,
    });

    let clear_src_r = D2D_RECT_F {
        left: edit_src_r.left - 3.0 * sc - 42.0 * sc,
        top: mb_y,
        right: edit_src_r.left - 3.0 * sc,
        bottom: mb_y + mb_h,
    };
    c.draw_pill_button_fade(
        clear_src_r,
        "清空",
        None,
        BtnStyle::Borderless,
        ht(MainHit::ClearSourceBtn),
        pressed == Some(MainHit::ClearSourceBtn),
        st.source_chars == 0,
        dpi,
        &pal,
    );
    hits.push(HitBox {
        id: MainHit::ClearSourceBtn,
        rect: clear_src_r,
        enabled: st.source_chars > 0,
    });

    let mut leftmost_src_btn = clear_src_r.left;
    if st.source_has_formula_or_table || st.source_preview_active {
        let src_prev_w = 54.0 * sc;
        let src_prev_r = D2D_RECT_F {
            left: leftmost_src_btn - 3.0 * sc - src_prev_w,
            top: mb_y,
            right: leftmost_src_btn - 3.0 * sc,
            bottom: mb_y + mb_h,
        };
        if src_prev_r.left >= left_card.left + 52.0 * sc {
            c.draw_pill_button_fade(
                src_prev_r,
                if st.source_preview_active { "源码" } else { "预览" },
                Some(if st.source_preview_active {
                    IconKind::Type
                } else {
                    IconKind::Eye
                }),
                if st.source_preview_active {
                    BtnStyle::SoftAccent
                } else {
                    BtnStyle::Borderless
                },
                ht(MainHit::SourcePreviewBtn),
                pressed == Some(MainHit::SourcePreviewBtn),
                st.source_chars == 0,
                dpi,
                &pal,
            );
            if !st.source_preview_active && st.source_has_formula_or_table && st.source_chars > 0 {
                c.fill_circle(
                    src_prev_r.right - 4.5 * sc,
                    src_prev_r.top + 4.5 * sc,
                    2.6 * sc,
                    pal.accent,
                    0.92,
                );
            }
            hits.push(HitBox {
                id: MainHit::SourcePreviewBtn,
                rect: src_prev_r,
                enabled: st.source_chars > 0,
            });
            leftmost_src_btn = src_prev_r.left;
        }
    }

    let polish_r = D2D_RECT_F {
        left: leftmost_src_btn - 3.0 * sc - 58.0 * sc,
        top: mb_y,
        right: leftmost_src_btn - 3.0 * sc,
        bottom: mb_y + mb_h,
    };
    if polish_r.left >= left_card.left + 52.0 * sc {
        c.draw_pill_button_fade(
            polish_r,
            "润色 ▾",
            None,
            BtnStyle::Borderless,
            ht(MainHit::PolishBtn),
            pressed == Some(MainHit::PolishBtn),
            st.source_chars == 0,
            dpi,
            &pal,
        );
        hits.push(HitBox {
            id: MainHit::PolishBtn,
            rect: polish_r,
            enabled: st.source_chars > 0,
        });
    }

    // Source card footer
    c.draw_line(
        left_card.left + 18.0 * sc,
        left_card.bottom - foot_h,
        left_card.right - 18.0 * sc,
        left_card.bottom - foot_h,
        hairline_rgb,
        hairline_alpha,
        1.0,
    );
    let src_meta = if st.glossary_hits > 0 {
        format!("{} 字符 · 命中 {} 条术语", st.source_chars, st.glossary_hits)
    } else {
        format!("{} 字符", st.source_chars)
    };
    c.draw_text(
        &src_meta,
        D2D_RECT_F {
            left: left_card.left + 18.0 * sc,
            top: left_card.bottom - foot_h,
            right: left_card.right - 18.0 * sc,
            bottom: left_card.bottom,
        },
        11.0 * sc,
        0,
        0,
        pal.muted,
        false,
    );
    if card_w >= 335.0 * sc {
        c.draw_text(
            "拖入文档/图片 · Ctrl+V 贴图识字",
            D2D_RECT_F {
                left: left_card.left + 130.0 * sc,
                top: left_card.bottom - foot_h,
                right: left_card.right - 18.0 * sc,
                bottom: left_card.bottom,
            },
            10.5 * sc,
            0,
            2,
            pal.muted,
            false,
        );
    } else if card_w >= 250.0 * sc {
        c.draw_text(
            "支持拖入文档或图片",
            D2D_RECT_F {
                left: left_card.left + 120.0 * sc,
                top: left_card.bottom - foot_h,
                right: left_card.right - 18.0 * sc,
                bottom: left_card.bottom,
            },
            10.5 * sc,
            0,
            2,
            pal.muted,
            false,
        );
    }

    // Right Card: Translation (`译文`) — equal Apple neutral elevation
    let right_card = D2D_RECT_F {
        left: left_card.right + gap,
        top: card_top,
        right: w - pad_x,
        bottom: card_bot,
    };
    c.draw_card(right_card, card_rad, pal.card_result, pal.border, pal.dark);
    c.draw_line(
        right_card.left + 18.0 * sc,
        right_card.top + head_h,
        right_card.right - 18.0 * sc,
        right_card.top + head_h,
        hairline_rgb,
        hairline_alpha,
        1.0,
    );
    c.draw_text(
        "译文",
        D2D_RECT_F {
            left: right_card.left + 18.0 * sc,
            top: right_card.top,
            right: right_card.left + 60.0 * sc,
            bottom: right_card.top + head_h,
        },
        12.5 * sc,
        1,
        0,
        pal.muted,
        false,
    );
    // Result header borderless micro-buttons: `互换` + `回译` + `收藏` + `复制`
    let copy_w = if st.copied_feedback { 66.0 * sc } else { 58.0 * sc };
    let copy_r = D2D_RECT_F {
        left: right_card.right - 14.0 * sc - copy_w,
        top: mb_y,
        right: right_card.right - 14.0 * sc,
        bottom: mb_y + mb_h,
    };
    c.draw_pill_button_fade(
        copy_r,
        if st.copied_feedback { "已复制" } else { "复制" },
        Some(IconKind::Copy),
        if st.copied_feedback {
            BtnStyle::SoftAccent
        } else {
            BtnStyle::Borderless
        },
        ht(MainHit::CopyBtn),
        pressed == Some(MainHit::CopyBtn),
        !st.has_result,
        dpi,
        &pal,
    );
    hits.push(HitBox {
        id: MainHit::CopyBtn,
        rect: copy_r,
        enabled: st.has_result,
    });

    let fav_r = D2D_RECT_F {
        left: copy_r.left - 3.0 * sc - 56.0 * sc,
        top: mb_y,
        right: copy_r.left - 3.0 * sc,
        bottom: mb_y + mb_h,
    };
    c.draw_pill_button_fade(
        fav_r,
        if st.is_favourite { "已藏" } else { "收藏" },
        Some(if st.is_favourite {
            IconKind::StarFilled
        } else {
            IconKind::Star
        }),
        if st.is_favourite {
            BtnStyle::SoftAccent
        } else {
            BtnStyle::Borderless
        },
        ht(MainHit::FavBtn),
        pressed == Some(MainHit::FavBtn),
        !st.has_result,
        dpi,
        &pal,
    );
    hits.push(HitBox {
        id: MainHit::FavBtn,
        rect: fav_r,
        enabled: st.has_result,
    });

    let mut leftmost_res_btn = fav_r.left;
    if st.result_can_preview
        && (st.has_result || st.result_preview_active || st.result_has_formula_or_table)
    {
        let prev_w = 56.0 * sc;
        let prev_r = D2D_RECT_F {
            left: leftmost_res_btn - 3.0 * sc - prev_w,
            top: mb_y,
            right: leftmost_res_btn - 3.0 * sc,
            bottom: mb_y + mb_h,
        };
        if prev_r.left >= right_card.left + 52.0 * sc {
            c.draw_pill_button_fade(
                prev_r,
                if st.result_preview_active { "源码" } else { "预览" },
                Some(if st.result_preview_active {
                    IconKind::Type
                } else {
                    IconKind::Eye
                }),
                if st.result_preview_active {
                    BtnStyle::SoftAccent
                } else {
                    BtnStyle::Borderless
                },
                ht(MainHit::ResultPreviewBtn),
                pressed == Some(MainHit::ResultPreviewBtn),
                false,
                dpi,
                &pal,
            );
            if !st.result_preview_active && st.result_has_formula_or_table {
                c.fill_circle(
                    prev_r.right - 4.5 * sc,
                    prev_r.top + 4.5 * sc,
                    2.6 * sc,
                    pal.accent,
                    0.92,
                );
            }
            hits.push(HitBox {
                id: MainHit::ResultPreviewBtn,
                rect: prev_r,
                enabled: true,
            });
            leftmost_res_btn = prev_r.left;
        }
    }
    if st.is_polish_result && st.has_result {
        let diff_r = D2D_RECT_F {
            left: leftmost_res_btn - 3.0 * sc - 68.0 * sc,
            top: mb_y,
            right: leftmost_res_btn - 3.0 * sc,
            bottom: mb_y + mb_h,
        };
        if diff_r.left >= right_card.left + 52.0 * sc {
            c.draw_pill_button_fade(
                diff_r,
                "差异对比",
                None,
                if st.polish_diff_enabled {
                    BtnStyle::SoftAccent
                } else {
                    BtnStyle::Borderless
                },
                ht(MainHit::PolishDiffBtn),
                pressed == Some(MainHit::PolishDiffBtn),
                false,
                dpi,
                &pal,
            );
            hits.push(HitBox {
                id: MainHit::PolishDiffBtn,
                rect: diff_r,
                enabled: true,
            });
            leftmost_res_btn = diff_r.left;
        }
    }
    let back_tr_r = D2D_RECT_F {
        left: leftmost_res_btn - 3.0 * sc - 42.0 * sc,
        top: mb_y,
        right: leftmost_res_btn - 3.0 * sc,
        bottom: mb_y + mb_h,
    };
    if back_tr_r.left >= right_card.left + 52.0 * sc {
        c.draw_pill_button_fade(
            back_tr_r,
            "回译",
            None,
            BtnStyle::Borderless,
            ht(MainHit::BackTranslateBtn),
            pressed == Some(MainHit::BackTranslateBtn),
            !st.has_result,
            dpi,
            &pal,
        );
        hits.push(HitBox {
            id: MainHit::BackTranslateBtn,
            rect: back_tr_r,
            enabled: st.has_result,
        });
        leftmost_res_btn = back_tr_r.left;

        let swap_r = D2D_RECT_F {
            left: back_tr_r.left - 3.0 * sc - 42.0 * sc,
            top: mb_y,
            right: back_tr_r.left - 3.0 * sc,
            bottom: mb_y + mb_h,
        };
        if swap_r.left >= right_card.left + 52.0 * sc {
            c.draw_pill_button_fade(
                swap_r,
                "互换",
                None,
                BtnStyle::Borderless,
                ht(MainHit::SwapBtn),
                pressed == Some(MainHit::SwapBtn),
                !st.has_result,
                dpi,
                &pal,
            );
            hits.push(HitBox {
                id: MainHit::SwapBtn,
                rect: swap_r,
                enabled: st.has_result,
            });
            leftmost_res_btn = swap_r.left;
        }
    }

    if !st.result_badge.is_empty() {
        let badge_left = right_card.left + 50.0 * sc;
        let max_badge_right = leftmost_res_btn - 6.0 * sc;
        let avail = max_badge_right - badge_left;
        if avail >= 42.0 * sc {
            let bw = ((st.result_badge.chars().count() as f32) * 8.6 + 16.0)
                .clamp(52.0, 152.0)
                * sc;
            let br = D2D_RECT_F {
                left: badge_left,
                top: right_card.top + (head_h - 20.0 * sc) * 0.5,
                right: (badge_left + bw).min(max_badge_right),
                bottom: right_card.top + (head_h + 20.0 * sc) * 0.5,
            };
            c.fill_round_rect(br, 6.0 * sc, pal.accent_soft, 1.0);
            c.draw_text(
                &st.result_badge,
                D2D_RECT_F {
                    left: br.left + 4.0 * sc,
                    top: br.top,
                    right: br.right - 4.0 * sc,
                    bottom: br.bottom,
                },
                10.5 * sc,
                1,
                1,
                pal.accent_text,
                false,
            );
        }
    }

    // Result card footer
    c.draw_line(
        right_card.left + 18.0 * sc,
        right_card.bottom - foot_h,
        right_card.right - 18.0 * sc,
        right_card.bottom - foot_h,
        hairline_rgb,
        hairline_alpha,
        1.0,
    );
    c.draw_text(
        &st.model_detail_name,
        D2D_RECT_F {
            left: right_card.left + 18.0 * sc,
            top: right_card.bottom - foot_h,
            right: right_card.right - 134.0 * sc,
            bottom: right_card.bottom,
        },
        11.0 * sc,
        0,
        0,
        pal.muted,
        false,
    );
    let typo_meta = format!("字号 {}pt · 行距 {}px", st.display.font_size, st.display.spacing);
    c.draw_text(
        &typo_meta,
        D2D_RECT_F {
            left: right_card.right - 144.0 * sc,
            top: right_card.bottom - foot_h,
            right: right_card.right - 18.0 * sc,
            bottom: right_card.bottom,
        },
        11.0 * sc,
        0,
        2,
        pal.muted,
        false,
    );

    // 3. Inline status strip (only when message present)
    if !st.status_text.is_empty() {
        let sy = h - footer_h - status_h;
        let color = if st.status_is_error {
            pal.error
        } else if st.status_is_success {
            pal.success
        } else {
            pal.muted
        };
        c.draw_text(
            &st.status_text,
            D2D_RECT_F {
                left: pad_x + 4.0 * sc,
                top: sy,
                right: w - pad_x,
                bottom: sy + status_h,
            },
            11.5 * sc,
            0,
            0,
            color,
            false,
        );
    }

    // 4. Clean Borderless Footer Action Strip
    let fy = h - footer_h;
    c.fill_rect(
        D2D_RECT_F {
            left: 0.0,
            top: fy,
            right: w,
            bottom: h,
        },
        pal.canvas,
        1.0,
    );
    c.draw_line(0.0, fy, w, fy, hairline_rgb, hairline_alpha, 1.0);

    let bh = 32.0 * sc;
    let by = fy + (footer_h - bh) * 0.5;
    let mut lx = pad_x;

    // Primary Right Action: `翻译  Ctrl+Enter` (+ `取消翻译` when running)
    let tr_w = 132.0 * sc;
    let tr_r = D2D_RECT_F {
        left: w - pad_x - tr_w,
        top: by,
        right: w - pad_x,
        bottom: by + bh,
    };
    let mut right_limit = tr_r.left - 8.0 * sc;
    if st.translating {
        let can_r = D2D_RECT_F {
            left: tr_r.left - 8.0 * sc - 80.0 * sc,
            top: by,
            right: tr_r.left - 8.0 * sc,
            bottom: by + bh,
        };
        c.draw_pill_button_fade(
            can_r,
            "取消翻译",
            None,
            BtnStyle::Secondary,
            ht(MainHit::CancelBtn),
            pressed == Some(MainHit::CancelBtn),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox {
            id: MainHit::CancelBtn,
            rect: can_r,
            enabled: true,
        });
        right_limit = can_r.left - 8.0 * sc;
    }

    // Left borderless utility tools (hover reveals crisp Apple rounded pill)
    for (id, label, icon, enabled, bw_log) in [
        (MainHit::ScreenshotBtn, "截屏翻译", IconKind::Screenshot, true, 96.0f32),
        (MainHit::DocTranslateBtn, "文档/图片", IconKind::Type, true, 94.0),
        (MainHit::AlignedBtn, "段落对照", IconKind::Columns, st.has_segments, 90.0),
        (MainHit::WordCardBtn, "生词卡", IconKind::Book, st.source_chars > 0, 76.0),
        (
            MainHit::CompareBtn,
            "精翻复核",
            IconKind::Zap,
            st.has_result && st.source_chars > 0,
            90.0,
        ),
        (MainHit::SpeakBtn, "朗读", IconKind::Speaker, st.has_result, 64.0),
    ] {
        let bw = bw_log * sc;
        let br = D2D_RECT_F {
            left: lx,
            top: by,
            right: lx + bw,
            bottom: by + bh,
        };
        if br.right <= right_limit {
            c.draw_pill_button_fade(
                br,
                label,
                Some(icon),
                BtnStyle::Borderless,
                ht(id),
                pressed == Some(id),
                !enabled,
                dpi,
                &pal,
            );
            hits.push(HitBox {
                id,
                rect: br,
                enabled,
            });
            lx = br.right + 4.0 * sc;
        }
    }

    let stop_r = D2D_RECT_F {
        left: lx,
        top: by,
        right: lx + 46.0 * sc,
        bottom: by + bh,
    };
    if stop_r.right <= right_limit {
        c.draw_pill_button_fade(
            stop_r,
            "停止",
            None,
            BtnStyle::Borderless,
            ht(MainHit::StopSpeakBtn),
            pressed == Some(MainHit::StopSpeakBtn),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox {
            id: MainHit::StopSpeakBtn,
            rect: stop_r,
            enabled: true,
        });
    }

    c.draw_pill_button_fade(
        tr_r,
        "翻译  Ctrl+Enter",
        None,
        BtnStyle::Primary,
        ht(MainHit::TranslateBtn),
        pressed == Some(MainHit::TranslateBtn),
        false,
        dpi,
        &pal,
    );
    hits.push(HitBox {
        id: MainHit::TranslateBtn,
        rect: tr_r,
        enabled: true,
    });
}

// ---------------------------------------------------------------------------
// 方案 A · 晴空流体 — Embedded 5-Section Fluent Settings View
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct DataOcrEngineLayout {
    #[cfg_attr(not(test), allow(dead_code))]
    stacked: bool,
    label_rect: D2D_RECT_F,
    buttons: [(MainHit, &'static str, &'static str, D2D_RECT_F); 4],
    row_h: f32,
}

fn data_ocr_engine_extra_h_logical(cw_log: f32) -> f32 {
    if cw_log < 520.0 {
        28.0
    } else {
        0.0
    }
}

fn compute_data_ocr_engine_layout(
    card_left: f32,
    card_right: f32,
    row_top: f32,
    sc: f32,
) -> DataOcrEngineLayout {
    let cw_log = (card_right - card_left) / sc.max(0.5);
    let specs = [
        (MainHit::OcrEngAuto, "auto", "自动", 54.0 * sc),
        (MainHit::OcrEngWinrt, "winrt", "Windows OCR", 96.0 * sc),
        (MainHit::OcrEngTesseract, "tesseract", "Tesseract", 76.0 * sc),
        (MainHit::OcrEngPaddleVl, "paddle_vl", "公式 OCR (VL)", 102.0 * sc),
    ];
    let gap = 6.0 * sc;
    let total_btn_w = specs.iter().map(|s| s.3).sum::<f32>() + gap * 3.0;
    let stacked = cw_log < 520.0;
    let (label_rect, btn_top, mut ex, row_h) = if stacked {
        (
            D2D_RECT_F {
                left: card_left + 18.0 * sc,
                top: row_top,
                right: card_right - 18.0 * sc,
                bottom: row_top + 22.0 * sc,
            },
            row_top + 28.0 * sc,
            card_left + 18.0 * sc,
            74.0 * sc,
        )
    } else {
        let start_x = card_right - 18.0 * sc - total_btn_w;
        (
            D2D_RECT_F {
                left: card_left + 18.0 * sc,
                top: row_top,
                right: (start_x - 10.0 * sc).max(card_left + 18.0 * sc),
                bottom: row_top + 30.0 * sc,
            },
            row_top,
            start_x,
            46.0 * sc,
        )
    };
    let mut buttons = [(MainHit::OcrEngAuto, "", "", D2D_RECT_F::default()); 4];
    for (idx, (hit, key, lbl, bw)) in specs.into_iter().enumerate() {
        let r = D2D_RECT_F {
            left: ex,
            top: btn_top,
            right: ex + bw,
            bottom: btn_top + 30.0 * sc,
        };
        buttons[idx] = (hit, key, lbl, r);
        ex += bw + gap;
    }
    DataOcrEngineLayout {
        stacked,
        label_rect,
        buttons,
        row_h,
    }
}

fn settings_content_bottom_logical(st: &MainViewState, w_log: f32) -> f32 {
    let cw_log = (w_log - 204.0 - 56.0).clamp(320.0, 740.0);
    match st.section {
        SettingsSection::Model => {
            if st.model_settings.backend == "cloud" {
                618.0
            } else {
                530.0
            }
        }
        SettingsSection::Display => 606.0,
        SettingsSection::Interaction => INTERACTION_CONTENT_BOTTOM_LOGICAL,
        SettingsSection::Data => 696.0 + data_ocr_engine_extra_h_logical(cw_log),
        SettingsSection::About => 340.0 + (COMPONENTS.len() as f32) * 52.0 + 16.0 + 14.0 + 30.0 + 28.0,
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_settings_view(
    c: &mut Canvas<'_>,
    w: f32,
    h: f32,
    sc: f32,
    dpi: u32,
    st: &MainViewState,
    hover: Option<MainHit>,
    pressed: Option<MainHit>,
    hover_t: &HashMap<MainHit, f32>,
    toggle_t: &HashMap<MainHit, f32>,
    is_maximized: bool,
    scroll_y: f32,
    focused_cloud_edit: Option<usize>,
    cloud_key_visible: bool,
    hits: &mut Vec<HitBox<MainHit>>,
) {
    let pal = st.palette;
    let rail_w = 204.0 * sc;
    let hairline_rgb = if pal.dark { 0xFFFFFF } else { 0x000000 };
    let hairline_alpha = if pal.dark { 0.065 } else { 0.06 };
    let card_rad = 14.0 * sc;
    let ht = |id: MainHit| hover_fade(hover_t, hover, id);
    let tt = |id: MainHit, on: bool| toggle_eased(toggle_t, id, on);

    // Left Navigation Rail
    c.fill_rect(
        D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: rail_w,
            bottom: h,
        },
        pal.header,
        1.0,
    );
    c.draw_line(rail_w, 0.0, rail_w, h, hairline_rgb, hairline_alpha, 1.0);

    let back_r = D2D_RECT_F {
        left: 14.0 * sc,
        top: 12.0 * sc,
        right: rail_w - 14.0 * sc,
        bottom: 44.0 * sc,
    };
    c.draw_pill_button_fade(
        back_r,
        "返回翻译",
        Some(IconKind::Back),
        BtnStyle::NavIdle,
        ht(MainHit::BackBtn),
        pressed == Some(MainHit::BackBtn),
        false,
        dpi,
        &pal,
    );
    hits.push(HitBox {
        id: MainHit::BackBtn,
        rect: back_r,
        enabled: true,
    });
    c.draw_line(18.0 * sc, 54.0 * sc, rail_w - 18.0 * sc, 54.0 * sc, hairline_rgb, hairline_alpha, 1.0);
    c.draw_text(
        "设置",
        D2D_RECT_F {
            left: 22.0 * sc,
            top: 66.0 * sc,
            right: rail_w - 16.0 * sc,
            bottom: 94.0 * sc,
        },
        17.0 * sc,
        2,
        0,
        pal.ink,
        false,
    );

    let sections = [
        (SettingsSection::Model, MainHit::NavModel, "模型与提示词", IconKind::Model),
        (SettingsSection::Display, MainHit::NavDisplay, "显示与排版", IconKind::Type),
        (SettingsSection::Interaction, MainHit::NavInteraction, "快捷键与启动", IconKind::Keyboard),
        (SettingsSection::Data, MainHit::NavData, "记录与资源", IconKind::History),
        (SettingsSection::About, MainHit::NavAbout, "关于", IconKind::Info),
    ];
    let mut ny = 104.0 * sc;
    for (sec, hit_id, label, icon) in sections {
        let nr = D2D_RECT_F {
            left: 14.0 * sc,
            top: ny,
            right: rail_w - 14.0 * sc,
            bottom: ny + 36.0 * sc,
        };
        let style = if st.section == sec {
            BtnStyle::NavSelected
        } else {
            BtnStyle::NavIdle
        };
        c.draw_pill_button_fade(
            nr,
            label,
            Some(icon),
            style,
            ht(hit_id),
            pressed == Some(hit_id),
            false,
            dpi,
            &pal,
        );
        if sec == SettingsSection::About && st.available_update.is_some() {
            c.fill_circle(
                nr.right - 14.0 * sc,
                (nr.top + nr.bottom) * 0.5,
                3.5 * sc,
                pal.accent,
                1.0,
            );
        }
        hits.push(HitBox {
            id: hit_id,
            rect: nr,
            enabled: true,
        });
        ny += 41.0 * sc;
    }

    // Bottom Exit button
    let exit_r = D2D_RECT_F {
        left: 14.0 * sc,
        top: h - 48.0 * sc,
        right: rail_w - 14.0 * sc,
        bottom: h - 14.0 * sc,
    };
    c.draw_line(18.0 * sc, exit_r.top - 10.0 * sc, rail_w - 18.0 * sc, exit_r.top - 10.0 * sc, hairline_rgb, hairline_alpha, 1.0);
    c.draw_pill_button_fade(
        exit_r,
        "退出应用",
        Some(IconKind::Exit),
        BtnStyle::NavIdle,
        ht(MainHit::ExitBtn),
        pressed == Some(MainHit::ExitBtn),
        false,
        dpi,
        &pal,
    );
    hits.push(HitBox {
        id: MainHit::ExitBtn,
        rect: exit_r,
        enabled: true,
    });

    // Top-right integrated Win11 Caption Buttons (pinned in same spot as Translation view)
    let cap_left = paint_caption_buttons(
        c,
        w,
        12.0 * sc,
        sc,
        is_maximized,
        hover,
        pressed,
        hover_t,
        &pal,
        hits,
    );

    // Right Content Area (airy 28px side margin, clean 80px header)
    let cx = rail_w + 28.0 * sc;
    let cw = (w - cx - 28.0 * sc).min(740.0 * sc).max(320.0 * sc);
    let title_right = (cx + cw).min(cap_left - 12.0 * sc);
    let (title, subtitle) = match st.section {
        SettingsSection::Model => ("模型与提示词", "选择本地 GGUF 模型或云端 OpenAI 接口，管理配置、提示词与术语表。"),
        SettingsSection::Display => ("显示与排版", "适用于主窗口和译文浮窗，修改后即时生效。"),
        SettingsSection::Interaction => (
            "快捷键与启动",
            "管理全局快捷键、悬浮快捷栏、托盘快捷点击与触发手势。",
        ),
        SettingsSection::Data => ("记录与资源", "管理本地历史、翻译缓存、空闲模型释放和截屏 OCR 布局。"),
        SettingsSection::About => ("关于蓝羽翻译", "Windows 原生 Rust + Direct2D 高性能桌面翻译工具。"),
    };
    c.draw_text(
        title,
        D2D_RECT_F {
            left: cx,
            top: 18.0 * sc,
            right: title_right,
            bottom: 48.0 * sc,
        },
        21.0 * sc,
        2,
        0,
        pal.ink,
        false,
    );
    c.draw_text(
        subtitle,
        D2D_RECT_F {
            left: cx,
            top: 50.0 * sc,
            right: cx + cw,
            bottom: 70.0 * sc,
        },
        12.0 * sc,
        0,
        0,
        pal.muted,
        false,
    );
    c.draw_line(cx, 80.0 * sc, cx + cw, 80.0 * sc, hairline_rgb, hairline_alpha, 1.0);

    let scroll_top = 81.0 * sc;
    let sy = -scroll_y * sc;
    let hits_before = hits.len();
    c.push_clip(D2D_RECT_F {
        left: rail_w,
        top: scroll_top,
        right: w,
        bottom: h,
    });

    match st.section {
        SettingsSection::Model => {
            // Card 1: Translation Profile (generous 86px height, symmetric 18px inner padding)
            let c1 = D2D_RECT_F {
                left: cx,
                top: 92.0 * sc + sy,
                right: cx + cw,
                bottom: 176.0 * sc + sy,
            };
            c.draw_card(c1, card_rad, pal.card, pal.border, pal.dark);
            c.draw_text(
                "翻译配置",
                D2D_RECT_F {
                    left: c1.left + 18.0 * sc,
                    top: c1.top + 14.0 * sc,
                    right: c1.right - 18.0 * sc,
                    bottom: c1.top + 34.0 * sc,
                },
                13.0 * sc,
                2,
                0,
                pal.ink,
                false,
            );
            let py = c1.top + 40.0 * sc;
            let ph = 30.0 * sc;
            let del_r = D2D_RECT_F { left: c1.right - 18.0 * sc - 58.0 * sc, top: py, right: c1.right - 18.0 * sc, bottom: py + ph };
            let ren_r = D2D_RECT_F { left: del_r.left - 8.0 * sc - 64.0 * sc, top: py, right: del_r.left - 8.0 * sc, bottom: py + ph };
            let sav_r = D2D_RECT_F { left: ren_r.left - 8.0 * sc - 70.0 * sc, top: py, right: ren_r.left - 8.0 * sc, bottom: py + ph };
            let pk_r = D2D_RECT_F { left: c1.left + 18.0 * sc, top: py, right: (sav_r.left - 12.0 * sc).max(c1.left + 140.0 * sc), bottom: py + ph };

            c.draw_pill_button_fade(pk_r, &format!("{}  ▾", st.active_profile), None, BtnStyle::Secondary, ht(MainHit::ProfilePicker), pressed == Some(MainHit::ProfilePicker), false, dpi, &pal);
            c.draw_pill_button_fade(sav_r, "另存为", None, BtnStyle::Secondary, ht(MainHit::ProfileSaveAs), pressed == Some(MainHit::ProfileSaveAs), false, dpi, &pal);
            c.draw_pill_button_fade(ren_r, "重命名", None, BtnStyle::Secondary, ht(MainHit::ProfileRename), pressed == Some(MainHit::ProfileRename), false, dpi, &pal);
            c.draw_pill_button_fade(del_r, "删除", None, BtnStyle::Secondary, ht(MainHit::ProfileDelete), pressed == Some(MainHit::ProfileDelete), st.profiles.len() <= 1, dpi, &pal);
            hits.push(HitBox { id: MainHit::ProfilePicker, rect: pk_r, enabled: true });
            hits.push(HitBox { id: MainHit::ProfileSaveAs, rect: sav_r, enabled: true });
            hits.push(HitBox { id: MainHit::ProfileRename, rect: ren_r, enabled: true });
            hits.push(HitBox { id: MainHit::ProfileDelete, rect: del_r, enabled: st.profiles.len() > 1 });

            // Card 2: Model Source (Local GGUF vs Cloud API)
            let is_cloud = st.model_settings.backend == "cloud";
            let c2 = D2D_RECT_F {
                left: cx,
                top: 190.0 * sc + sy,
                right: cx + cw,
                bottom: (if is_cloud { 506.0 } else { 418.0 }) * sc + sy,
            };
            c.draw_card(c2, card_rad, pal.card, pal.border, pal.dark);
            c.draw_text(
                "模型来源",
                D2D_RECT_F { left: c2.left + 18.0 * sc, top: c2.top + 14.0 * sc, right: c2.right - 18.0 * sc, bottom: c2.top + 36.0 * sc },
                13.0 * sc,
                2,
                0,
                pal.ink,
                false,
            );
            // Segmented control
            let seg_shell = D2D_RECT_F {
                left: c2.left + 18.0 * sc,
                top: c2.top + 44.0 * sc,
                right: c2.left + 328.0 * sc,
                bottom: c2.top + 78.0 * sc,
            };
            c.fill_round_rect(seg_shell, 9.5 * sc, pal.subtle, 1.0);
            let seg_l = D2D_RECT_F { left: seg_shell.left + 3.0 * sc, top: seg_shell.top + 3.0 * sc, right: (seg_shell.left + seg_shell.right) * 0.5 - 1.5 * sc, bottom: seg_shell.bottom - 3.0 * sc };
            let seg_r = D2D_RECT_F { left: (seg_shell.left + seg_shell.right) * 0.5 + 1.5 * sc, top: seg_shell.top + 3.0 * sc, right: seg_shell.right - 3.0 * sc, bottom: seg_shell.bottom - 3.0 * sc };
            c.draw_pill_button_fade(seg_l, "本地模型 (GGUF)", None, if !is_cloud { BtnStyle::Primary } else { BtnStyle::Borderless }, ht(MainHit::SegLocal), pressed == Some(MainHit::SegLocal), false, dpi, &pal);
            c.draw_pill_button_fade(seg_r, "云端 API (OpenAI)", None, if is_cloud { BtnStyle::Primary } else { BtnStyle::Borderless }, ht(MainHit::SegCloud), pressed == Some(MainHit::SegCloud), false, dpi, &pal);
            hits.push(HitBox { id: MainHit::SegLocal, rect: seg_l, enabled: true });
            hits.push(HitBox { id: MainHit::SegCloud, rect: seg_r, enabled: true });

            if !is_cloud {
                let y1 = c2.top + 94.0 * sc;
                c.draw_text("模型文件", D2D_RECT_F { left: c2.left + 18.0 * sc, top: y1, right: c2.left + 100.0 * sc, bottom: y1 + 30.0 * sc }, 12.0 * sc, 0, 0, pal.muted, false);
                let mp_label = st
                    .model_settings
                    .model_path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| format!("默认 ({MODEL_FILE})"));
                let br_btn = D2D_RECT_F { left: c2.right - 18.0 * sc - 86.0 * sc, top: y1, right: c2.right - 18.0 * sc, bottom: y1 + 30.0 * sc };
                let mgr_btn = D2D_RECT_F { left: br_btn.left - 8.0 * sc - 90.0 * sc, top: y1, right: br_btn.left - 8.0 * sc, bottom: y1 + 30.0 * sc };
                c.draw_text(&mp_label, D2D_RECT_F { left: c2.left + 108.0 * sc, top: y1, right: mgr_btn.left - 12.0 * sc, bottom: y1 + 30.0 * sc }, 12.5 * sc, 1, 0, pal.ink, false);
                c.draw_pill_button_fade(mgr_btn, "模型管理…", None, BtnStyle::SoftAccent, ht(MainHit::ManageModels), pressed == Some(MainHit::ManageModels), false, dpi, &pal);
                c.draw_pill_button_fade(br_btn, "浏览模型…", None, BtnStyle::Secondary, ht(MainHit::BrowseModel), pressed == Some(MainHit::BrowseModel), false, dpi, &pal);
                hits.push(HitBox { id: MainHit::ManageModels, rect: mgr_btn, enabled: true });
                hits.push(HitBox { id: MainHit::BrowseModel, rect: br_btn, enabled: true });

                let y2 = y1 + 44.0 * sc;
                c.draw_text("推理设备", D2D_RECT_F { left: c2.left + 18.0 * sc, top: y2, right: c2.left + 100.0 * sc, bottom: y2 + 30.0 * sc }, 12.0 * sc, 0, 0, pal.muted, false);
                let da = D2D_RECT_F { left: c2.left + 108.0 * sc, top: y2, right: c2.left + 244.0 * sc, bottom: y2 + 30.0 * sc };
                let dc = D2D_RECT_F { left: da.right + 8.0 * sc, top: y2, right: da.right + 108.0 * sc, bottom: y2 + 30.0 * sc };
                let is_cpu = st.inference_device == "cpu";
                c.draw_pill_button_fade(da, "自动（GPU 优先）", None, if !is_cpu { BtnStyle::SoftAccent } else { BtnStyle::Secondary }, ht(MainHit::DevAuto), pressed == Some(MainHit::DevAuto), false, dpi, &pal);
                c.draw_pill_button_fade(dc, "仅 CPU", None, if is_cpu { BtnStyle::SoftAccent } else { BtnStyle::Secondary }, ht(MainHit::DevCpu), pressed == Some(MainHit::DevCpu), false, dpi, &pal);
                hits.push(HitBox { id: MainHit::DevAuto, rect: da, enabled: true });
                hits.push(HitBox { id: MainHit::DevCpu, rect: dc, enabled: true });

                let y3 = y2 + 44.0 * sc;
                let state_desc = format!("{} · {}", st.model_detail_name, st.model_detail_device);
                c.draw_text(&state_desc, D2D_RECT_F { left: c2.left + 18.0 * sc, top: y3, right: c2.right - 216.0 * sc, bottom: y3 + 30.0 * sc }, 12.0 * sc, 0, 0, pal.muted, false);
                let ul = D2D_RECT_F { left: c2.right - 18.0 * sc - 80.0 * sc, top: y3, right: c2.right - 18.0 * sc, bottom: y3 + 30.0 * sc };
                let ld = D2D_RECT_F { left: ul.left - 8.0 * sc - 98.0 * sc, top: y3, right: ul.left - 8.0 * sc, bottom: y3 + 30.0 * sc };
                let ld_label = if st.model_state == "ready" { "重新加载" } else { "加载模型" };
                c.draw_pill_button_fade(ld, ld_label, Some(IconKind::Reload), BtnStyle::SoftAccent, ht(MainHit::ModelLoadBtn), pressed == Some(MainHit::ModelLoadBtn), st.model_state == "loading", dpi, &pal);
                c.draw_pill_button_fade(ul, "卸载释放", None, BtnStyle::Secondary, ht(MainHit::ModelUnloadBtn), pressed == Some(MainHit::ModelUnloadBtn), st.model_state != "ready", dpi, &pal);
                hits.push(HitBox { id: MainHit::ModelLoadBtn, rect: ld, enabled: st.model_state != "loading" });
                hits.push(HitBox { id: MainHit::ModelUnloadBtn, rect: ul, enabled: st.model_state == "ready" });
            } else {
                // Provider presets & /models discovery row
                let py_row = c2.top + 90.0 * sc;
                c.draw_text(
                    "快捷预设",
                    D2D_RECT_F { left: c2.left + 18.0 * sc, top: py_row, right: c2.left + 110.0 * sc, bottom: py_row + 30.0 * sc },
                    12.0 * sc,
                    0,
                    0,
                    pal.muted,
                    false,
                );
                let preset_r = D2D_RECT_F {
                    left: c2.left + 116.0 * sc,
                    top: py_row,
                    right: c2.left + 232.0 * sc,
                    bottom: py_row + 30.0 * sc,
                };
                let fetch_r = D2D_RECT_F {
                    left: preset_r.right + 8.0 * sc,
                    top: py_row,
                    right: preset_r.right + 98.0 * sc,
                    bottom: py_row + 30.0 * sc,
                };
                c.draw_pill_button_fade(
                    preset_r,
                    "常用服务商 ▾",
                    None,
                    BtnStyle::SoftAccent,
                    ht(MainHit::CloudPresetBtn),
                    pressed == Some(MainHit::CloudPresetBtn),
                    false,
                    dpi,
                    &pal,
                );
                c.draw_pill_button_fade(
                    fetch_r,
                    if st.cloud_fetching_models { "拉取中…" } else { "拉取模型" },
                    None,
                    BtnStyle::Secondary,
                    ht(MainHit::CloudFetchModelsBtn),
                    pressed == Some(MainHit::CloudFetchModelsBtn),
                    st.cloud_fetching_models,
                    dpi,
                    &pal,
                );
                hits.push(HitBox { id: MainHit::CloudPresetBtn, rect: preset_r, enabled: true });
                hits.push(HitBox { id: MainHit::CloudFetchModelsBtn, rect: fetch_r, enabled: !st.cloud_fetching_models });
                if c2.right - 18.0 * sc - (fetch_r.right + 12.0 * sc) >= 110.0 * sc {
                    c.draw_text(
                        "支持 OpenAI 兼容 /models",
                        D2D_RECT_F {
                            left: fetch_r.right + 12.0 * sc,
                            top: py_row,
                            right: c2.right - 18.0 * sc,
                            bottom: py_row + 30.0 * sc,
                        },
                        11.0 * sc,
                        0,
                        0,
                        pal.muted,
                        false,
                    );
                }

                // Cloud fields labels + Apple 34px rounded input shells (native HWND edits placed with 12px inner padding)
                let labels = ["API 地址", "模型名称", "API 密钥"];
                for (i, lbl) in labels.iter().enumerate() {
                    let y = c2.top + (132.0 + (i as f32) * 44.0) * sc;
                    c.draw_text(
                        lbl,
                        D2D_RECT_F { left: c2.left + 18.0 * sc, top: y, right: c2.left + 110.0 * sc, bottom: y + 34.0 * sc },
                        12.0 * sc,
                        0,
                        0,
                        pal.muted,
                        false,
                    );
                    let shell = D2D_RECT_F {
                        left: c2.left + 116.0 * sc,
                        top: y,
                        right: c2.right - 18.0 * sc,
                        bottom: y + 34.0 * sc,
                    };
                    c.fill_round_rect(shell, 9.0 * sc, pal.card, 1.0);
                    if focused_cloud_edit == Some(i) {
                        c.stroke_round_rect(shell, 9.0 * sc, pal.accent, 1.0, 1.5 * sc);
                    } else {
                        c.stroke_round_rect(
                            shell,
                            9.0 * sc,
                            hairline_rgb,
                            if pal.dark { 0.12 } else { 0.10 },
                            1.0,
                        );
                    }
                    if i == 2 {
                        let eye_w = 28.0 * sc;
                        let eye_r = D2D_RECT_F {
                            left: shell.right - 3.0 * sc - eye_w,
                            top: shell.top + 3.0 * sc,
                            right: shell.right - 3.0 * sc,
                            bottom: shell.bottom - 3.0 * sc,
                        };
                        c.draw_pill_button_fade(
                            eye_r,
                            "",
                            Some(if cloud_key_visible {
                                IconKind::EyeOff
                            } else {
                                IconKind::Eye
                            }),
                            BtnStyle::Borderless,
                            ht(MainHit::CloudKeyEyeBtn),
                            pressed == Some(MainHit::CloudKeyEyeBtn),
                            false,
                            dpi,
                            &pal,
                        );
                        hits.push(HitBox {
                            id: MainHit::CloudKeyEyeBtn,
                            rect: eye_r,
                            enabled: true,
                        });
                    }
                }
                let by = c2.bottom - 48.0 * sc;
                let sv = D2D_RECT_F { left: c2.right - 18.0 * sc - 98.0 * sc, top: by, right: c2.right - 18.0 * sc, bottom: by + 32.0 * sc };
                let ts = D2D_RECT_F { left: sv.left - 8.0 * sc - 94.0 * sc, top: by, right: sv.left - 8.0 * sc, bottom: by + 32.0 * sc };
                c.draw_pill_button_fade(ts, if st.cloud_testing { "测试中…" } else { "测试连接" }, None, BtnStyle::Secondary, ht(MainHit::CloudTestBtn), pressed == Some(MainHit::CloudTestBtn), st.cloud_testing, dpi, &pal);
                c.draw_pill_button_fade(sv, "保存配置", None, BtnStyle::Primary, ht(MainHit::CloudSaveBtn), pressed == Some(MainHit::CloudSaveBtn), false, dpi, &pal);
                hits.push(HitBox { id: MainHit::CloudTestBtn, rect: ts, enabled: !st.cloud_testing });
                hits.push(HitBox { id: MainHit::CloudSaveBtn, rect: sv, enabled: true });

                if !st.cloud_feedback.is_empty() {
                    c.draw_text(
                        &st.cloud_feedback,
                        D2D_RECT_F { left: c2.left + 18.0 * sc, top: by, right: ts.left - 12.0 * sc, bottom: by + 32.0 * sc },
                        11.5 * sc,
                        0,
                        0,
                        if st.cloud_feedback_error { pal.error } else { pal.success },
                        false,
                    );
                }
            }

            // Card 3: Prompt & Glossary
            let c3_top = c2.bottom + 14.0 * sc;
            let c3 = D2D_RECT_F { left: cx, top: c3_top, right: cx + cw, bottom: c3_top + 72.0 * sc };
            c.draw_card(c3, card_rad, pal.card, pal.border, pal.dark);
            let p_desc = if st.model_settings.prompt_template.is_some() {
                "提示词：已自定义"
            } else {
                "提示词：默认模板"
            };
            let g_desc = format!(
                "术语表：{} 条 · 代码保护{}",
                st.glossary.entries.len(),
                if st.glossary.protect_literals { "开" } else { "关" }
            );
            c.draw_text(
                &format!("{p_desc}    ·    {g_desc}"),
                D2D_RECT_F { left: c3.left + 18.0 * sc, top: c3.top, right: c3.right - 224.0 * sc, bottom: c3.bottom },
                12.5 * sc,
                0,
                0,
                pal.ink,
                false,
            );
            let gl_r = D2D_RECT_F { left: c3.right - 18.0 * sc - 90.0 * sc, top: c3.top + 21.0 * sc, right: c3.right - 18.0 * sc, bottom: c3.top + 51.0 * sc };
            let pr_r = D2D_RECT_F { left: gl_r.left - 8.0 * sc - 100.0 * sc, top: c3.top + 21.0 * sc, right: gl_r.left - 8.0 * sc, bottom: c3.top + 51.0 * sc };
            c.draw_pill_button_fade(pr_r, "编辑提示词", None, BtnStyle::Secondary, ht(MainHit::EditPromptBtn), pressed == Some(MainHit::EditPromptBtn), false, dpi, &pal);
            c.draw_pill_button_fade(gl_r, "术语表…", None, BtnStyle::Secondary, ht(MainHit::EditGlossaryBtn), pressed == Some(MainHit::EditGlossaryBtn), false, dpi, &pal);
            hits.push(HitBox { id: MainHit::EditPromptBtn, rect: pr_r, enabled: true });
            hits.push(HitBox { id: MainHit::EditGlossaryBtn, rect: gl_r, enabled: true });
        }

        SettingsSection::Display => {
            // Exact symmetrical 5-row proportions (zero awkward bottom void!)
            let split = (cw * 0.57).max(284.0 * sc).min((cw - 160.0 * sc).max(250.0 * sc));
            let card_bot_y = 378.0 * sc + sy;
            let left = D2D_RECT_F { left: cx, top: 92.0 * sc + sy, right: cx + split, bottom: card_bot_y };
            c.draw_card(left, card_rad, pal.card, pal.border, pal.dark);

            // Row 1: Font Family
            let r1y = left.top + 18.0 * sc;
            c.draw_text("译文字体", D2D_RECT_F { left: left.left + 18.0 * sc, top: r1y, right: left.left + 114.0 * sc, bottom: r1y + 30.0 * sc }, 12.5 * sc, 1, 0, pal.ink, false);
            let fam_label = FONT_CHOICES
                .iter()
                .find(|(_, v)| *v == st.display.font_family)
                .map(|(l, _)| *l)
                .unwrap_or("默认（随应用）");
            let fp_r = D2D_RECT_F { left: left.right - 18.0 * sc - 172.0 * sc, top: r1y, right: left.right - 18.0 * sc, bottom: r1y + 30.0 * sc };
            c.draw_pill_button_fade(fp_r, &format!("{fam_label} ▾"), None, BtnStyle::Secondary, ht(MainHit::FontPicker), pressed == Some(MainHit::FontPicker), false, dpi, &pal);
            hits.push(HitBox { id: MainHit::FontPicker, rect: fp_r, enabled: true });

            // Row 2: Font Size
            let r2y = r1y + 54.0 * sc;
            c.draw_line(left.left + 18.0 * sc, r2y - 12.0 * sc, left.right - 18.0 * sc, r2y - 12.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            c.draw_text("译文字号", D2D_RECT_F { left: left.left + 18.0 * sc, top: r2y, right: left.left + 120.0 * sc, bottom: r2y + 30.0 * sc }, 12.5 * sc, 1, 0, pal.ink, false);
            let fp = D2D_RECT_F { left: left.right - 18.0 * sc - 30.0 * sc, top: r2y, right: left.right - 18.0 * sc, bottom: r2y + 30.0 * sc };
            let fm = D2D_RECT_F { left: fp.left - 66.0 * sc - 30.0 * sc, top: r2y, right: fp.left - 66.0 * sc, bottom: r2y + 30.0 * sc };
            c.draw_pill_button_fade(fm, "−", None, BtnStyle::Secondary, ht(MainHit::FontSizeMinus), pressed == Some(MainHit::FontSizeMinus), st.display.font_size <= MIN_FONT_SIZE, dpi, &pal);
            c.draw_text(&format!("{} pt", st.display.font_size), D2D_RECT_F { left: fm.right, top: r2y, right: fp.left, bottom: r2y + 30.0 * sc }, 12.5 * sc, 1, 1, pal.ink, false);
            c.draw_pill_button_fade(fp, "+", None, BtnStyle::Secondary, ht(MainHit::FontSizePlus), pressed == Some(MainHit::FontSizePlus), st.display.font_size >= MAX_FONT_SIZE, dpi, &pal);
            hits.push(HitBox { id: MainHit::FontSizeMinus, rect: fm, enabled: st.display.font_size > MIN_FONT_SIZE });
            hits.push(HitBox { id: MainHit::FontSizePlus, rect: fp, enabled: st.display.font_size < MAX_FONT_SIZE });

            // Row 3: Spacing
            let r3y = r2y + 54.0 * sc;
            c.draw_line(left.left + 18.0 * sc, r3y - 12.0 * sc, left.right - 18.0 * sc, r3y - 12.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            c.draw_text("译文间距", D2D_RECT_F { left: left.left + 18.0 * sc, top: r3y, right: left.left + 120.0 * sc, bottom: r3y + 30.0 * sc }, 12.5 * sc, 1, 0, pal.ink, false);
            let sp_p = D2D_RECT_F { left: left.right - 18.0 * sc - 30.0 * sc, top: r3y, right: left.right - 18.0 * sc, bottom: r3y + 30.0 * sc };
            let sp_m = D2D_RECT_F { left: sp_p.left - 66.0 * sc - 30.0 * sc, top: r3y, right: sp_p.left - 66.0 * sc, bottom: r3y + 30.0 * sc };
            c.draw_pill_button_fade(sp_m, "−", None, BtnStyle::Secondary, ht(MainHit::SpacingMinus), pressed == Some(MainHit::SpacingMinus), st.display.spacing <= MIN_SPACING, dpi, &pal);
            c.draw_text(&format!("{} px", st.display.spacing), D2D_RECT_F { left: sp_m.right, top: r3y, right: sp_p.left, bottom: r3y + 30.0 * sc }, 12.5 * sc, 1, 1, pal.ink, false);
            c.draw_pill_button_fade(sp_p, "+", None, BtnStyle::Secondary, ht(MainHit::SpacingPlus), pressed == Some(MainHit::SpacingPlus), st.display.spacing >= MAX_SPACING, dpi, &pal);
            hits.push(HitBox { id: MainHit::SpacingMinus, rect: sp_m, enabled: st.display.spacing > MIN_SPACING });
            hits.push(HitBox { id: MainHit::SpacingPlus, rect: sp_p, enabled: st.display.spacing < MAX_SPACING });

            // Row 4: Hover button size
            let r4y = r3y + 54.0 * sc;
            c.draw_line(left.left + 18.0 * sc, r4y - 12.0 * sc, left.right - 18.0 * sc, r4y - 12.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            c.draw_text("划词按钮大小", D2D_RECT_F { left: left.left + 18.0 * sc, top: r4y, right: left.left + 120.0 * sc, bottom: r4y + 30.0 * sc }, 12.5 * sc, 1, 0, pal.ink, false);
            let mut bx = left.right - 18.0 * sc - 138.0 * sc;
            for (hit, key, lbl) in [
                (MainHit::BtnSizeSmall, "small", "小"),
                (MainHit::BtnSizeMedium, "medium", "中"),
                (MainHit::BtnSizeLarge, "large", "大"),
            ] {
                let br = D2D_RECT_F { left: bx, top: r4y, right: bx + 42.0 * sc, bottom: r4y + 30.0 * sc };
                let on = st.display.button_size == key;
                c.draw_pill_button_fade(br, lbl, None, if on { BtnStyle::Primary } else { BtnStyle::Secondary }, ht(hit), pressed == Some(hit), false, dpi, &pal);
                hits.push(HitBox { id: hit, rect: br, enabled: true });
                bx += 48.0 * sc;
            }

            // Row 5: Manual Theme Mode (`跟随系统` / `浅色` / `深色`)
            let r5y = r4y + 54.0 * sc;
            c.draw_line(left.left + 18.0 * sc, r5y - 12.0 * sc, left.right - 18.0 * sc, r5y - 12.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            c.draw_text("界面主题", D2D_RECT_F { left: left.left + 18.0 * sc, top: r5y, right: left.left + 90.0 * sc, bottom: r5y + 30.0 * sc }, 12.5 * sc, 1, 0, pal.ink, false);
            let mut tx = left.right - 18.0 * sc - 168.0 * sc;
            for (hit, key, lbl, bw) in [
                (MainHit::ThemeSystem, "system", "跟随系统", 68.0 * sc),
                (MainHit::ThemeLight, "light", "浅色", 45.0 * sc),
                (MainHit::ThemeDark, "dark", "深色", 45.0 * sc),
            ] {
                let tr = D2D_RECT_F { left: tx, top: r5y, right: tx + bw, bottom: r5y + 30.0 * sc };
                let on = st.preferences.theme_mode == key;
                c.draw_pill_button_fade(tr, lbl, None, if on { BtnStyle::Primary } else { BtnStyle::Secondary }, ht(hit), pressed == Some(hit), false, dpi, &pal);
                hits.push(HitBox { id: hit, rect: tr, enabled: true });
                tx += bw + 5.0 * sc;
            }

            // Right Live Preview Card (symmetric height & generous 16px internal padding)
            let prev = D2D_RECT_F { left: left.right + 16.0 * sc, top: 92.0 * sc + sy, right: cx + cw, bottom: card_bot_y };
            c.draw_card(prev, card_rad, pal.card, pal.border, pal.dark);
            c.draw_text("实时预览", D2D_RECT_F { left: prev.left + 18.0 * sc, top: prev.top + 16.0 * sc, right: prev.right - 18.0 * sc, bottom: prev.top + 38.0 * sc }, 13.0 * sc, 2, 0, pal.ink, false);
            let sample_box = D2D_RECT_F { left: prev.left + 18.0 * sc, top: prev.top + 48.0 * sc, right: prev.right - 18.0 * sc, bottom: prev.bottom - 72.0 * sc };
            c.fill_round_rect(sample_box, 10.0 * sc, pal.subtle, 1.0);
            c.stroke_round_rect(sample_box, 10.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            let sample_sz = (st.display.font_size as f32 * (96.0 / 72.0)).clamp(10.0, 24.0) * sc;
            c.draw_text_preview(
                "好的想法始于一个问题。\n每天留一点时间核对译文，细节会更清楚。",
                D2D_RECT_F { left: sample_box.left + 16.0 * sc, top: sample_box.top + 14.0 * sc, right: sample_box.right - 16.0 * sc, bottom: sample_box.bottom - 12.0 * sc },
                &st.display.font_family,
                sample_sz,
                st.display.spacing as f32 * sc,
                pal.ink,
            );
            c.draw_text("划词按钮预览", D2D_RECT_F { left: prev.left + 18.0 * sc, top: prev.bottom - 56.0 * sc, right: prev.right - 72.0 * sc, bottom: prev.bottom - 16.0 * sc }, 12.0 * sc, 0, 0, pal.muted, false);
            let bsz = st.display.button_px() as f32 * sc;
            let badge_r = D2D_RECT_F {
                left: prev.right - 18.0 * sc - bsz,
                top: prev.bottom - 36.0 * sc - bsz * 0.5,
                right: prev.right - 18.0 * sc,
                bottom: prev.bottom - 36.0 * sc + bsz * 0.5,
            };
            c.draw_brand_logo(badge_r);

            // Card 2: Markdown / Formula / WebView2 Rendering Settings
            let md_card = D2D_RECT_F {
                left: cx,
                top: 392.0 * sc + sy,
                right: cx + cw,
                bottom: 582.0 * sc + sy,
            };
            c.draw_card(md_card, card_rad, pal.card, pal.border, pal.dark);
            draw_toggle_row(
                c,
                md_card.left,
                md_card.right,
                md_card.top + 13.0 * sc,
                "译文 Markdown / 代码渲染",
                "将常规译文中的代码块、行内代码、粗体、列表、公式与表格渲染为排版样式（复制仍为原始源码）。",
                tt(MainHit::ToggleMarkdownRender, st.preferences.markdown_render_enabled),
                MainHit::ToggleMarkdownRender,
                sc,
                &pal,
                hits,
            );
            c.draw_line(
                md_card.left + 18.0 * sc,
                md_card.top + 68.0 * sc,
                md_card.right - 18.0 * sc,
                md_card.top + 68.0 * sc,
                hairline_rgb,
                hairline_alpha,
                1.0,
            );
            draw_toggle_row(
                c,
                md_card.left,
                md_card.right,
                md_card.top + 80.0 * sc,
                "公式 / 表格自动渲染预览",
                "检测到 LaTeX 数学公式或 Markdown / HTML 表格时自动切换离线 KaTeX 渲染预览。",
                tt(MainHit::ToggleAutoPreviewFormula, st.preferences.auto_preview_formula),
                MainHit::ToggleAutoPreviewFormula,
                sc,
                &pal,
                hits,
            );
            c.draw_line(
                md_card.left + 18.0 * sc,
                md_card.top + 136.0 * sc,
                md_card.right - 18.0 * sc,
                md_card.top + 136.0 * sc,
                hairline_rgb,
                hairline_alpha,
                1.0,
            );
            let wv_row_y = md_card.top + 144.0 * sc;
            let wv_dot_y = wv_row_y + 16.0 * sc;
            if let Some(ref ver) = st.webview2_version {
                c.fill_circle(md_card.left + 23.0 * sc, wv_dot_y, 4.0 * sc, pal.success, 1.0);
                let msg = format!("WebView2 渲染引擎已就绪 (v{ver}) · 100% 离线 KaTeX 公式与表格渲染");
                c.draw_text(
                    &msg,
                    D2D_RECT_F {
                        left: md_card.left + 35.0 * sc,
                        top: wv_row_y + 4.0 * sc,
                        right: md_card.right - 18.0 * sc,
                        bottom: wv_row_y + 28.0 * sc,
                    },
                    11.5 * sc,
                    0,
                    0,
                    pal.muted,
                    false,
                );
            } else {
                c.fill_circle(md_card.left + 23.0 * sc, wv_dot_y, 4.0 * sc, pal.error, 0.9);
                let dl_w = 136.0 * sc;
                let dl_r = D2D_RECT_F {
                    left: md_card.right - 18.0 * sc - dl_w,
                    top: wv_row_y + 2.0 * sc,
                    right: md_card.right - 18.0 * sc,
                    bottom: wv_row_y + 30.0 * sc,
                };
                c.draw_text(
                    "未检测到 Edge WebView2 运行时（当前使用原生轻量排版兜底）",
                    D2D_RECT_F {
                        left: md_card.left + 35.0 * sc,
                        top: wv_row_y + 4.0 * sc,
                        right: dl_r.left - 10.0 * sc,
                        bottom: wv_row_y + 28.0 * sc,
                    },
                    11.5 * sc,
                    0,
                    0,
                    pal.muted,
                    false,
                );
                c.draw_pill_button_fade(
                    dl_r,
                    "下载 WebView2 运行时",
                    None,
                    BtnStyle::SoftAccent,
                    ht(MainHit::DownloadWebView2Btn),
                    pressed == Some(MainHit::DownloadWebView2Btn),
                    false,
                    dpi,
                    &pal,
                );
                hits.push(HitBox {
                    id: MainHit::DownloadWebView2Btn,
                    rect: dl_r,
                    enabled: true,
                });
            }
        }

        SettingsSection::Interaction => {
            // Card 1: Global Hotkeys & App Rules
            let c1 = D2D_RECT_F { left: cx, top: 92.0 * sc + sy, right: cx + cw, bottom: 236.0 * sc + sy };
            c.draw_card(c1, card_rad, pal.card, pal.border, pal.dark);
            c.draw_text("快捷键与应用规则", D2D_RECT_F { left: c1.left + 18.0 * sc, top: c1.top + 16.0 * sc, right: c1.right - 126.0 * sc, bottom: c1.top + 38.0 * sc }, 13.0 * sc, 2, 0, pal.ink, false);
            let sum1 = format!("划词  {}    ·    截屏  {}", st.interaction.selection.label(), st.interaction.screenshot.label());
            let sum2 = format!("原地替换  {}    ·    截屏识字  {}", st.interaction.replace_selection.label(), st.interaction.ocr_only.label());
            let sum3 = format!("聚光灯快译  {}", st.interaction.spotlight_hotkey.label());
            c.draw_text(&sum1, D2D_RECT_F { left: c1.left + 18.0 * sc, top: c1.top + 44.0 * sc, right: c1.right - 126.0 * sc, bottom: c1.top + 64.0 * sc }, 12.0 * sc, 0, 0, pal.muted, false);
            c.draw_text(&sum2, D2D_RECT_F { left: c1.left + 18.0 * sc, top: c1.top + 66.0 * sc, right: c1.right - 126.0 * sc, bottom: c1.top + 86.0 * sc }, 12.0 * sc, 0, 0, pal.muted, false);
            c.draw_text(&sum3, D2D_RECT_F { left: c1.left + 18.0 * sc, top: c1.top + 88.0 * sc, right: c1.right - 126.0 * sc, bottom: c1.top + 108.0 * sc }, 12.0 * sc, 0, 0, pal.muted, false);
            c.draw_text("支持 F1–F11 单键直达（F12 为系统保留键）", D2D_RECT_F { left: c1.left + 18.0 * sc, top: c1.top + 112.0 * sc, right: c1.right - 126.0 * sc, bottom: c1.top + 130.0 * sc }, 11.0 * sc, 0, 0, pal.muted, false);
            let eb = D2D_RECT_F { left: c1.right - 18.0 * sc - 90.0 * sc, top: c1.top + 56.0 * sc, right: c1.right - 18.0 * sc, bottom: c1.top + 88.0 * sc };
            c.draw_pill_button_fade(eb, "编辑规则", None, BtnStyle::Secondary, ht(MainHit::EditRulesBtn), pressed == Some(MainHit::EditRulesBtn), false, dpi, &pal);
            hits.push(HitBox { id: MainHit::EditRulesBtn, rect: eb, enabled: true });

            // Card 2: Bluefeather Floating Quick Bar
            let c_qb = D2D_RECT_F { left: cx, top: 250.0 * sc + sy, right: cx + cw, bottom: 434.0 * sc + sy };
            c.draw_card(c_qb, card_rad, pal.card, pal.border, pal.dark);
            let reset_r = D2D_RECT_F { left: c_qb.right - 18.0 * sc - 120.0 * sc, top: c_qb.top + 10.0 * sc, right: c_qb.right - 18.0 * sc, bottom: c_qb.top + 38.0 * sc };
            c.draw_text("羽蓝悬浮快捷栏", D2D_RECT_F { left: c_qb.left + 18.0 * sc, top: c_qb.top + 14.0 * sc, right: reset_r.left - 12.0 * sc, bottom: c_qb.top + 36.0 * sc }, 13.0 * sc, 2, 0, pal.ink, false);
            c.draw_pill_button_fade(reset_r, "重置快捷栏位置", None, BtnStyle::Secondary, ht(MainHit::ResetQuickBarPosBtn), pressed == Some(MainHit::ResetQuickBarPosBtn), false, dpi, &pal);
            hits.push(HitBox { id: MainHit::ResetQuickBarPosBtn, rect: reset_r, enabled: true });
            c.draw_line(c_qb.left + 18.0 * sc, c_qb.top + 48.0 * sc, c_qb.right - 18.0 * sc, c_qb.top + 48.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            draw_toggle_row(
                c,
                c_qb.left,
                c_qb.right,
                c_qb.top + 60.0 * sc,
                "显示桌面悬浮快捷栏",
                "桌面边缘悬浮快捷胶囊，一键直达常用功能。",
                tt(MainHit::ToggleQuickBar, st.preferences.quick_bar_enabled),
                MainHit::ToggleQuickBar,
                sc,
                &pal,
                hits,
            );
            c.draw_line(c_qb.left + 18.0 * sc, c_qb.top + 114.0 * sc, c_qb.right - 18.0 * sc, c_qb.top + 114.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            draw_toggle_row(
                c,
                c_qb.left,
                c_qb.right,
                c_qb.top + 126.0 * sc,
                "贴边自动隐身",
                "贴近屏幕外沿自动收起为蓝羽光条，悬停展开。",
                tt(MainHit::ToggleQuickBarAutoHide, st.preferences.quick_bar_auto_hide),
                MainHit::ToggleQuickBarAutoHide,
                sc,
                &pal,
                hits,
            );

            // Card 3: Taskbar Tray Quick Clicks
            let c_tray = D2D_RECT_F { left: cx, top: 448.0 * sc + sy, right: cx + cw, bottom: 624.0 * sc + sy };
            c.draw_card(c_tray, card_rad, pal.card, pal.border, pal.dark);
            c.draw_text("任务栏托盘快捷点击", D2D_RECT_F { left: c_tray.left + 18.0 * sc, top: c_tray.top + 14.0 * sc, right: c_tray.right - 18.0 * sc, bottom: c_tray.top + 36.0 * sc }, 13.0 * sc, 2, 0, pal.ink, false);
            c.draw_line(c_tray.left + 18.0 * sc, c_tray.top + 46.0 * sc, c_tray.right - 18.0 * sc, c_tray.top + 46.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            let left_lbl = format!("{} ▾", choice_label(TRAY_LEFT_CLICK_CHOICES, &st.preferences.tray_left_click, "打开主窗口"));
            draw_selector_row(
                c,
                c_tray.left,
                c_tray.right,
                c_tray.top + 58.0 * sc,
                "托盘左键单击",
                "单击通知区域蓝羽图标时触发的动作。",
                &left_lbl,
                124.0 * sc,
                MainHit::TrayLeftClickPicker,
                ht(MainHit::TrayLeftClickPicker),
                pressed == Some(MainHit::TrayLeftClickPicker),
                sc,
                dpi,
                &pal,
                hits,
            );
            c.draw_line(c_tray.left + 18.0 * sc, c_tray.top + 110.0 * sc, c_tray.right - 18.0 * sc, c_tray.top + 110.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            let mid_lbl = format!("{} ▾", choice_label(TRAY_MIDDLE_CLICK_CHOICES, &st.preferences.tray_middle_click, "截屏翻译"));
            draw_selector_row(
                c,
                c_tray.left,
                c_tray.right,
                c_tray.top + 122.0 * sc,
                "托盘中键单击",
                "中键点击通知区域蓝羽图标时触发。",
                &mid_lbl,
                124.0 * sc,
                MainHit::TrayMiddleClickPicker,
                ht(MainHit::TrayMiddleClickPicker),
                pressed == Some(MainHit::TrayMiddleClickPicker),
                sc,
                dpi,
                &pal,
                hits,
            );

            // Card 4: Minimalist Trigger Gestures (Double-Tap Modifier + Mouse Side Buttons)
            let c_gest = D2D_RECT_F { left: cx, top: 638.0 * sc + sy, right: cx + cw, bottom: 968.0 * sc + sy };
            c.draw_card(c_gest, card_rad, pal.card, pal.border, pal.dark);
            c.draw_text("极简触发手势", D2D_RECT_F { left: c_gest.left + 18.0 * sc, top: c_gest.top + 14.0 * sc, right: c_gest.right - 18.0 * sc, bottom: c_gest.top + 36.0 * sc }, 13.0 * sc, 2, 0, pal.ink, false);
            c.draw_line(c_gest.left + 18.0 * sc, c_gest.top + 46.0 * sc, c_gest.right - 18.0 * sc, c_gest.top + 46.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            let dt_mod_lbl = format!("{} ▾", choice_label(DOUBLE_TAP_MOD_CHOICES, &st.preferences.double_tap_modifier, "关闭"));
            draw_selector_row(
                c,
                c_gest.left,
                c_gest.right,
                c_gest.top + 58.0 * sc,
                "双击修饰键",
                "连按两次修饰键触发；关闭时不装键盘钩子。",
                &dt_mod_lbl,
                124.0 * sc,
                MainHit::DoubleTapModPicker,
                ht(MainHit::DoubleTapModPicker),
                pressed == Some(MainHit::DoubleTapModPicker),
                sc,
                dpi,
                &pal,
                hits,
            );
            c.draw_line(c_gest.left + 18.0 * sc, c_gest.top + 110.0 * sc, c_gest.right - 18.0 * sc, c_gest.top + 110.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            let dt_act_lbl = format!("{} ▾", choice_label(DOUBLE_TAP_ACTION_CHOICES, &st.preferences.double_tap_action, "截屏翻译"));
            draw_selector_row(
                c,
                c_gest.left,
                c_gest.right,
                c_gest.top + 122.0 * sc,
                "双击触发动作",
                "双击修饰键后执行的功能，全屏自动避让。",
                &dt_act_lbl,
                124.0 * sc,
                MainHit::DoubleTapActionPicker,
                ht(MainHit::DoubleTapActionPicker),
                pressed == Some(MainHit::DoubleTapActionPicker),
                sc,
                dpi,
                &pal,
                hits,
            );
            c.draw_line(c_gest.left + 18.0 * sc, c_gest.top + 174.0 * sc, c_gest.right - 18.0 * sc, c_gest.top + 174.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            let x1_lbl = format!("{} ▾", choice_label(MOUSE_XBUTTON_CHOICES, &st.preferences.mouse_xbutton1_action, "无操作"));
            draw_selector_row(
                c,
                c_gest.left,
                c_gest.right,
                c_gest.top + 186.0 * sc,
                "鼠标侧键 1 (X1)",
                "鼠标后退侧键快捷动作，全屏自动放行。",
                &x1_lbl,
                124.0 * sc,
                MainHit::MouseX1Picker,
                ht(MainHit::MouseX1Picker),
                pressed == Some(MainHit::MouseX1Picker),
                sc,
                dpi,
                &pal,
                hits,
            );
            c.draw_line(c_gest.left + 18.0 * sc, c_gest.top + 238.0 * sc, c_gest.right - 18.0 * sc, c_gest.top + 238.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            let x2_lbl = format!("{} ▾", choice_label(MOUSE_XBUTTON_CHOICES, &st.preferences.mouse_xbutton2_action, "无操作"));
            draw_selector_row(
                c,
                c_gest.left,
                c_gest.right,
                c_gest.top + 250.0 * sc,
                "鼠标侧键 2 (X2)",
                "鼠标前进侧键快捷动作，全屏自动放行。",
                &x2_lbl,
                124.0 * sc,
                MainHit::MouseX2Picker,
                ht(MainHit::MouseX2Picker),
                pressed == Some(MainHit::MouseX2Picker),
                sc,
                dpi,
                &pal,
                hits,
            );
            c.draw_text(
                "设为「无操作」时 100% 透传，不影响浏览器前进/后退。",
                D2D_RECT_F { left: c_gest.left + 18.0 * sc, top: c_gest.top + 298.0 * sc, right: c_gest.right - 18.0 * sc, bottom: c_gest.top + 318.0 * sc },
                11.0 * sc,
                0,
                0,
                pal.muted,
                false,
            );

            // Card 5: Selection Popup & Launch on Startup
            let c2 = D2D_RECT_F { left: cx, top: 982.0 * sc + sy, right: cx + cw, bottom: 1188.0 * sc + sy };
            c.draw_card(c2, card_rad, pal.card, pal.border, pal.dark);
            draw_toggle_row(c, c2.left, c2.right, c2.top + 16.0 * sc, "划词浮窗", "选中文字后在光标旁轻巧浮现蓝羽按钮。", tt(MainHit::TogglePopup, st.preferences.popup_enabled), MainHit::TogglePopup, sc, &pal, hits);
            c.draw_line(c2.left + 18.0 * sc, c2.top + 70.0 * sc, c2.right - 18.0 * sc, c2.top + 70.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            draw_toggle_row(c, c2.left, c2.right, c2.top + 84.0 * sc, "划词直出词卡", "选中单个词时直接展示结构化词卡释义（免再点击词卡）。", tt(MainHit::ToggleAutoWordCard, st.preferences.auto_word_card_on_single_word), MainHit::ToggleAutoWordCard, sc, &pal, hits);
            c.draw_line(c2.left + 18.0 * sc, c2.top + 138.0 * sc, c2.right - 18.0 * sc, c2.top + 138.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            draw_toggle_row(c, c2.left, c2.right, c2.top + 152.0 * sc, "开机自动启动", "登录 Windows 后在通知区域静默运行（极低占用）。", tt(MainHit::ToggleStartup, st.startup_enabled), MainHit::ToggleStartup, sc, &pal, hits);
            c.draw_text("关闭主窗口后，蓝羽翻译会继续在系统通知区域常驻运行。", D2D_RECT_F { left: cx + 2.0 * sc, top: c2.bottom + 14.0 * sc, right: cx + cw, bottom: c2.bottom + 36.0 * sc }, 11.5 * sc, 0, 0, pal.muted, false);
        }

        SettingsSection::Data => {
            let c1 = D2D_RECT_F { left: cx, top: 92.0 * sc + sy, right: cx + cw, bottom: 344.0 * sc + sy };
            c.draw_card(c1, card_rad, pal.card, pal.border, pal.dark);
            draw_toggle_row(c, c1.left, c1.right, c1.top + 16.0 * sc, "自动保存历史", "在本机 SQLite 保存原文与译文，可搜索、收藏和导出。", tt(MainHit::ToggleHistory, st.preferences.history_enabled), MainHit::ToggleHistory, sc, &pal, hits);
            c.draw_line(c1.left + 18.0 * sc, c1.top + 68.0 * sc, c1.right - 18.0 * sc, c1.top + 68.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            draw_toggle_row(c, c1.left, c1.right, c1.top + 80.0 * sc, "复用翻译缓存", "相同内容与配置再次翻译时，毫秒级直接返回已有译文。", tt(MainHit::ToggleCache, st.preferences.cache_enabled), MainHit::ToggleCache, sc, &pal, hits);
            c.draw_line(c1.left + 18.0 * sc, c1.top + 132.0 * sc, c1.right - 18.0 * sc, c1.top + 132.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            let tm_desc = format!(
                "按句复用历史译文并向大模型提供相似句参考 · 已记忆 {} 条句对",
                st.tm_entry_count
            );
            draw_toggle_row(c, c1.left, c1.right, c1.top + 144.0 * sc, "句级翻译记忆（TM）", &tm_desc, tt(MainHit::ToggleTm, st.preferences.tm_enabled), MainHit::ToggleTm, sc, &pal, hits);
            c.draw_line(c1.left + 18.0 * sc, c1.top + 196.0 * sc, c1.right - 18.0 * sc, c1.top + 196.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            let vocab_btn_lbl = if st.vocab_due_count > 0 {
                format!("生词本 · {}", st.vocab_due_count)
            } else {
                "生词本复习".to_string()
            };
            let hb = D2D_RECT_F { left: c1.left + 18.0 * sc, top: c1.bottom - 44.0 * sc, right: c1.left + 110.0 * sc, bottom: c1.bottom - 14.0 * sc };
            let vb = D2D_RECT_F { left: hb.right + 8.0 * sc, top: hb.top, right: hb.right + 104.0 * sc, bottom: hb.bottom };
            let cb = D2D_RECT_F { left: vb.right + 8.0 * sc, top: hb.top, right: vb.right + 92.0 * sc, bottom: hb.bottom };
            let tmb = D2D_RECT_F { left: cb.right + 8.0 * sc, top: hb.top, right: (cb.right + 92.0 * sc).min(c1.right - 18.0 * sc), bottom: hb.bottom };
            c.draw_pill_button_fade(hb, "历史与收藏", None, BtnStyle::Secondary, ht(MainHit::OpenHistoryBtn), pressed == Some(MainHit::OpenHistoryBtn), false, dpi, &pal);
            c.draw_pill_button_fade(vb, &vocab_btn_lbl, None, BtnStyle::SoftAccent, ht(MainHit::OpenVocabBtn), pressed == Some(MainHit::OpenVocabBtn), false, dpi, &pal);
            c.draw_pill_button_fade(cb, "清空缓存", None, BtnStyle::Secondary, ht(MainHit::ClearCacheBtn), pressed == Some(MainHit::ClearCacheBtn), false, dpi, &pal);
            c.draw_pill_button_fade(tmb, "清空记忆", None, BtnStyle::Secondary, ht(MainHit::ClearTmBtn), pressed == Some(MainHit::ClearTmBtn), st.tm_entry_count == 0, dpi, &pal);
            hits.push(HitBox { id: MainHit::OpenHistoryBtn, rect: hb, enabled: true });
            hits.push(HitBox { id: MainHit::OpenVocabBtn, rect: vb, enabled: true });
            hits.push(HitBox { id: MainHit::ClearCacheBtn, rect: cb, enabled: true });
            hits.push(HitBox { id: MainHit::ClearTmBtn, rect: tmb, enabled: st.tm_entry_count > 0 });

            let ocr_extra = data_ocr_engine_extra_h_logical(cw / sc.max(0.5)) * sc;
            let c2 = D2D_RECT_F { left: cx, top: 358.0 * sc + sy, right: cx + cw, bottom: 668.0 * sc + ocr_extra + sy };
            c.draw_card(c2, card_rad, pal.card, pal.border, pal.dark);
            let y1 = c2.top + 16.0 * sc;
            c.draw_text("空闲释放本地模型", D2D_RECT_F { left: c2.left + 18.0 * sc, top: y1, right: c2.right - 160.0 * sc, bottom: y1 + 22.0 * sc }, 12.5 * sc, 2, 0, pal.ink, false);
            c.draw_text("无操作达到时长后自动卸载释放显存与内存。", D2D_RECT_F { left: c2.left + 18.0 * sc, top: y1 + 22.0 * sc, right: c2.right - 160.0 * sc, bottom: y1 + 40.0 * sc }, 11.0 * sc, 0, 0, pal.muted, false);
            let idle_lbl = if st.preferences.idle_minutes == 0 {
                "始终保留 ▾".to_string()
            } else {
                format!("{} 分钟 ▾", st.preferences.idle_minutes)
            };
            let id_r = D2D_RECT_F { left: c2.right - 18.0 * sc - 112.0 * sc, top: y1 + 6.0 * sc, right: c2.right - 18.0 * sc, bottom: y1 + 36.0 * sc };
            c.draw_pill_button_fade(id_r, &idle_lbl, None, BtnStyle::Secondary, ht(MainHit::IdlePicker), pressed == Some(MainHit::IdlePicker), false, dpi, &pal);
            hits.push(HitBox { id: MainHit::IdlePicker, rect: id_r, enabled: true });

            c.draw_line(c2.left + 18.0 * sc, c2.top + 70.0 * sc, c2.right - 18.0 * sc, c2.top + 70.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            let yv = c2.top + 84.0 * sc;
            let mut vx = c2.right - 18.0 * sc - (56.0 + 76.0 + 68.0 + 12.0) * sc;
            c.draw_text("截屏视觉直译", D2D_RECT_F { left: c2.left + 18.0 * sc, top: yv, right: (vx - 10.0 * sc).max(c2.left + 18.0 * sc), bottom: yv + 30.0 * sc }, 12.5 * sc, 2, 0, pal.ink, false);
            for (hit, key, lbl, bw) in [
                (MainHit::VisionAuto, "auto", "自动", 56.0 * sc),
                (MainHit::VisionAlways, "always", "始终启用", 76.0 * sc),
                (MainHit::VisionOff, "off", "仅 OCR", 68.0 * sc),
            ] {
                let r = D2D_RECT_F { left: vx, top: yv, right: vx + bw, bottom: yv + 30.0 * sc };
                let on = st.preferences.vision_mode == key;
                c.draw_pill_button_fade(r, lbl, None, if on { BtnStyle::SoftAccent } else { BtnStyle::Secondary }, ht(hit), pressed == Some(hit), false, dpi, &pal);
                hits.push(HitBox { id: hit, rect: r, enabled: true });
                vx += bw + 6.0 * sc;
            }

            c.draw_line(c2.left + 18.0 * sc, c2.top + 130.0 * sc, c2.right - 18.0 * sc, c2.top + 130.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            let y2 = c2.top + 144.0 * sc;
            let ocr_layout = compute_data_ocr_engine_layout(c2.left, c2.right, y2, sc);
            c.draw_text("截屏 OCR 引擎", ocr_layout.label_rect, 12.5 * sc, 2, 0, pal.ink, false);
            for (hit, key, lbl, r) in ocr_layout.buttons {
                let on = st.preferences.ocr_engine == key;
                c.draw_pill_button_fade(r, lbl, None, if on { BtnStyle::SoftAccent } else { BtnStyle::Secondary }, ht(hit), pressed == Some(hit), false, dpi, &pal);
                hits.push(HitBox { id: hit, rect: r, enabled: true });
            }

            let sep3_y = y2 + ocr_layout.row_h;
            c.draw_line(c2.left + 18.0 * sc, sep3_y, c2.right - 18.0 * sc, sep3_y, hairline_rgb, hairline_alpha, 1.0);
            let y3 = sep3_y + 14.0 * sc;
            let mut ox = c2.right - 18.0 * sc - 234.0 * sc;
            c.draw_text("截屏 OCR 识别布局", D2D_RECT_F { left: c2.left + 18.0 * sc, top: y3, right: (ox - 10.0 * sc).max(c2.left + 18.0 * sc), bottom: y3 + 30.0 * sc }, 12.5 * sc, 2, 0, pal.ink, false);
            for (hit, key, lbl) in [
                (MainHit::OcrAuto, "auto", "自动分析"),
                (MainHit::OcrBlock, "block", "单块文字"),
                (MainHit::OcrSparse, "sparse", "零散文字"),
            ] {
                let r = D2D_RECT_F { left: ox, top: y3, right: ox + 74.0 * sc, bottom: y3 + 30.0 * sc };
                let on = st.preferences.ocr_layout == key;
                c.draw_pill_button_fade(r, lbl, None, if on { BtnStyle::SoftAccent } else { BtnStyle::Secondary }, ht(hit), pressed == Some(hit), false, dpi, &pal);
                hits.push(HitBox { id: hit, rect: r, enabled: true });
                ox += 80.0 * sc;
            }

            let sep4_y = sep3_y + 60.0 * sc;
            c.draw_line(c2.left + 18.0 * sc, sep4_y, c2.right - 18.0 * sc, sep4_y, hairline_rgb, hairline_alpha, 1.0);
            let y4 = sep4_y + 14.0 * sc;
            c.draw_text("朗读语速", D2D_RECT_F { left: c2.left + 18.0 * sc, top: y4, right: c2.left + 140.0 * sc, bottom: y4 + 30.0 * sc }, 12.5 * sc, 2, 0, pal.ink, false);
            let mut sx_rate = c2.right - 18.0 * sc - (58.0 * 4.0 + 6.0 * 3.0) * sc;
            for (idx, &(code, _full_lbl)) in SPEECH_RATES.iter().enumerate() {
                let short_lbl = code.replace('x', "×");
                let r = D2D_RECT_F { left: sx_rate, top: y4, right: sx_rate + 58.0 * sc, bottom: y4 + 30.0 * sc };
                let on = st.preferences.speech_rate == code;
                c.draw_pill_button_fade(
                    r,
                    &short_lbl,
                    None,
                    if on { BtnStyle::SoftAccent } else { BtnStyle::Secondary },
                    ht(MainHit::SpeechRate(idx)),
                    pressed == Some(MainHit::SpeechRate(idx)),
                    false,
                    dpi,
                    &pal,
                );
                hits.push(HitBox { id: MainHit::SpeechRate(idx), rect: r, enabled: true });
                sx_rate += 64.0 * sc;
            }
        }

        SettingsSection::About => {
            let c1 = D2D_RECT_F { left: cx, top: 92.0 * sc + sy, right: cx + cw, bottom: 176.0 * sc + sy };
            c.draw_card(c1, card_rad, pal.card, pal.border, pal.dark);
            c.draw_brand_logo(D2D_RECT_F { left: c1.left + 18.0 * sc, top: c1.top + 21.0 * sc, right: c1.left + 60.0 * sc, bottom: c1.top + 63.0 * sc });
            let em_r = D2D_RECT_F { left: c1.right - 18.0 * sc - 86.0 * sc, top: c1.top + 27.0 * sc, right: c1.right - 18.0 * sc, bottom: c1.top + 57.0 * sc };
            let upd_btn_w = if st.available_update.is_some() { 98.0 * sc } else { 86.0 * sc };
            let upd_r = D2D_RECT_F { left: em_r.left - 8.0 * sc - upd_btn_w, top: c1.top + 27.0 * sc, right: em_r.left - 8.0 * sc, bottom: c1.top + 57.0 * sc };
            c.draw_text(&format!("{PRODUCT_NAME}  v{APP_VERSION}"), D2D_RECT_F { left: c1.left + 74.0 * sc, top: c1.top + 18.0 * sc, right: upd_r.left - 12.0 * sc, bottom: c1.top + 42.0 * sc }, 15.0 * sc, 2, 0, pal.ink, false);
            let sub_line = match &st.available_update {
                Some(ver) => format!("发现新版本 v{ver} · 联系邮箱：{CONTACT_EMAIL}"),
                None => format!("联系邮箱：{CONTACT_EMAIL}"),
            };
            c.draw_text(&sub_line, D2D_RECT_F { left: c1.left + 74.0 * sc, top: c1.top + 44.0 * sc, right: upd_r.left - 12.0 * sc, bottom: c1.top + 64.0 * sc }, 11.5 * sc, 0, 0, if st.available_update.is_some() { pal.accent_text } else { pal.muted }, false);
            let (upd_lbl, upd_style) = if st.checking_update {
                ("检查中…".to_string(), BtnStyle::SoftAccent)
            } else if let Some(ref ver) = st.available_update {
                (format!("升级 v{ver}"), BtnStyle::Primary)
            } else {
                ("检查更新".to_string(), BtnStyle::SoftAccent)
            };
            c.draw_pill_button_fade(upd_r, &upd_lbl, None, upd_style, ht(MainHit::CheckUpdateBtn), pressed == Some(MainHit::CheckUpdateBtn), st.checking_update, dpi, &pal);
            c.draw_pill_button_fade(em_r, "复制邮箱", None, BtnStyle::Secondary, ht(MainHit::CopyEmailBtn), pressed == Some(MainHit::CopyEmailBtn), false, dpi, &pal);
            hits.push(HitBox { id: MainHit::CheckUpdateBtn, rect: upd_r, enabled: !st.checking_update });
            hits.push(HitBox { id: MainHit::CopyEmailBtn, rect: em_r, enabled: true });

            // Online Update Preferences Card
            let c_upd = D2D_RECT_F { left: cx, top: 190.0 * sc + sy, right: cx + cw, bottom: 326.0 * sc + sy };
            c.draw_card(c_upd, card_rad, pal.card, pal.border, pal.dark);
            draw_toggle_row(
                c,
                c_upd.left,
                c_upd.right,
                c_upd.top + 16.0 * sc,
                "启动时自动检查更新",
                "后台静默检测新版本（每日最多一次），支持应用内极速热更新。",
                tt(MainHit::ToggleAutoUpdate, st.preferences.auto_check_updates),
                MainHit::ToggleAutoUpdate,
                sc,
                &pal,
                hits,
            );
            c.draw_line(c_upd.left + 18.0 * sc, c_upd.top + 70.0 * sc, c_upd.right - 18.0 * sc, c_upd.top + 70.0 * sc, hairline_rgb, hairline_alpha, 1.0);
            let ym = c_upd.top + 82.0 * sc;
            c.draw_text("更新下载源", D2D_RECT_F { left: c_upd.left + 18.0 * sc, top: ym, right: c_upd.right - 186.0 * sc, bottom: ym + 22.0 * sc }, 12.5 * sc, 2, 0, pal.ink, false);
            c.draw_text("GitHub 下载慢时可切换加速镜像或填写自定义 HTTPS 代理。", D2D_RECT_F { left: c_upd.left + 18.0 * sc, top: ym + 22.0 * sc, right: c_upd.right - 186.0 * sc, bottom: ym + 40.0 * sc }, 11.0 * sc, 0, 0, pal.muted, false);
            let mir_lbl = format!("{} ▾", short_mirror_label(&st.preferences.update_mirror));
            let mir_r = D2D_RECT_F { left: c_upd.right - 18.0 * sc - 156.0 * sc, top: ym + 5.0 * sc, right: c_upd.right - 18.0 * sc, bottom: ym + 35.0 * sc };
            c.draw_pill_button_fade(mir_r, &mir_lbl, None, BtnStyle::Secondary, ht(MainHit::MirrorPicker), pressed == Some(MainHit::MirrorPicker), false, dpi, &pal);
            hits.push(HitBox { id: MainHit::MirrorPicker, rect: mir_r, enabled: true });

            let c2 = D2D_RECT_F { left: cx, top: 340.0 * sc + sy, right: cx + cw, bottom: 340.0 * sc + sy + (COMPONENTS.len() as f32) * 52.0 * sc + 16.0 * sc };
            c.draw_card(c2, card_rad, pal.card, pal.border, pal.dark);
            for (i, &(role, name, lic, _url)) in COMPONENTS.iter().enumerate() {
                let ry = c2.top + 8.0 * sc + (i as f32) * 52.0 * sc;
                if i > 0 {
                    c.draw_line(c2.left + 18.0 * sc, ry, c2.right - 18.0 * sc, ry, hairline_rgb, hairline_alpha, 1.0);
                }
                c.draw_text(name, D2D_RECT_F { left: c2.left + 18.0 * sc, top: ry + 6.0 * sc, right: c2.right - 114.0 * sc, bottom: ry + 26.0 * sc }, 12.0 * sc, 2, 0, pal.ink, false);
                c.draw_text(&format!("{role} · {lic}"), D2D_RECT_F { left: c2.left + 18.0 * sc, top: ry + 26.0 * sc, right: c2.right - 114.0 * sc, bottom: ry + 44.0 * sc }, 11.0 * sc, 0, 0, pal.muted, false);
                let sr = D2D_RECT_F { left: c2.right - 18.0 * sc - 80.0 * sc, top: ry + 12.0 * sc, right: c2.right - 18.0 * sc, bottom: ry + 40.0 * sc };
                c.draw_pill_button_fade(sr, "查看来源", None, BtnStyle::Secondary, ht(MainHit::CompSource(i)), pressed == Some(MainHit::CompSource(i)), false, dpi, &pal);
                hits.push(HitBox { id: MainHit::CompSource(i), rect: sr, enabled: true });
            }

            let fy = c2.bottom + 14.0 * sc;
            let l1 = D2D_RECT_F { left: cx, top: fy, right: cx + 96.0 * sc, bottom: fy + 30.0 * sc };
            let l2 = D2D_RECT_F { left: l1.right + 8.0 * sc, top: fy, right: l1.right + 104.0 * sc, bottom: fy + 30.0 * sc };
            c.draw_pill_button_fade(l1, "组件许可", None, BtnStyle::Secondary, ht(MainHit::OpenLicensesBtn), pressed == Some(MainHit::OpenLicensesBtn), false, dpi, &pal);
            c.draw_pill_button_fade(l2, "OCR 许可", None, BtnStyle::Secondary, ht(MainHit::OpenOcrLicensesBtn), pressed == Some(MainHit::OpenOcrLicensesBtn), false, dpi, &pal);
            hits.push(HitBox { id: MainHit::OpenLicensesBtn, rect: l1, enabled: true });
            hits.push(HitBox { id: MainHit::OpenOcrLicensesBtn, rect: l2, enabled: true });
        }
    }

    c.pop_clip();

    // Clip hit-boxes inside the scrolled viewport so controls hidden behind the sticky header cannot be clicked
    let mut i = hits_before;
    while i < hits.len() {
        let r = &mut hits[i].rect;
        if r.bottom <= scroll_top || r.top >= h {
            hits.remove(i);
            continue;
        }
        if r.top < scroll_top {
            r.top = scroll_top;
        }
        if r.bottom > h {
            r.bottom = h;
        }
        i += 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_toggle_row(
    c: &mut Canvas<'_>,
    left: f32,
    right: f32,
    top: f32,
    title: &str,
    desc: &str,
    progress: f32,
    hit_id: MainHit,
    sc: f32,
    pal: &Palette,
    hits: &mut Vec<HitBox<MainHit>>,
) {
    c.draw_text(
        title,
        D2D_RECT_F {
            left: left + 18.0 * sc,
            top,
            right: right - 76.0 * sc,
            bottom: top + 22.0 * sc,
        },
        12.5 * sc,
        2,
        0,
        pal.ink,
        false,
    );
    c.draw_text(
        desc,
        D2D_RECT_F {
            left: left + 18.0 * sc,
            top: top + 22.0 * sc,
            right: right - 76.0 * sc,
            bottom: top + 40.0 * sc,
        },
        11.0 * sc,
        0,
        0,
        pal.muted,
        false,
    );
    let tr = D2D_RECT_F {
        left: right - 18.0 * sc - 40.0 * sc,
        top: top + 10.0 * sc,
        right: right - 18.0 * sc,
        bottom: top + 30.0 * sc,
    };
    c.draw_toggle_progress(tr, progress, pal);
    hits.push(HitBox {
        id: hit_id,
        rect: tr,
        enabled: true,
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_selector_row(
    c: &mut Canvas<'_>,
    left: f32,
    right: f32,
    top: f32,
    title: &str,
    desc: &str,
    pill_label: &str,
    pill_w: f32,
    hit_id: MainHit,
    hover_fade: f32,
    pressed: bool,
    sc: f32,
    dpi: u32,
    pal: &Palette,
    hits: &mut Vec<HitBox<MainHit>>,
) {
    let pr = D2D_RECT_F {
        left: right - 18.0 * sc - pill_w,
        top: top + 5.0 * sc,
        right: right - 18.0 * sc,
        bottom: top + 35.0 * sc,
    };
    let text_right = (pr.left - 12.0 * sc).max(left + 18.0 * sc);
    c.draw_text(
        title,
        D2D_RECT_F {
            left: left + 18.0 * sc,
            top,
            right: text_right,
            bottom: top + 22.0 * sc,
        },
        12.5 * sc,
        2,
        0,
        pal.ink,
        false,
    );
    c.draw_text(
        desc,
        D2D_RECT_F {
            left: left + 18.0 * sc,
            top: top + 22.0 * sc,
            right: text_right,
            bottom: top + 40.0 * sc,
        },
        11.0 * sc,
        0,
        0,
        pal.muted,
        false,
    );
    c.draw_pill_button_fade(
        pr,
        pill_label,
        None,
        BtnStyle::Secondary,
        hover_fade,
        pressed,
        false,
        dpi,
        pal,
    );
    hits.push(HitBox {
        id: hit_id,
        rect: pr,
        enabled: true,
    });
}

// ---------------------------------------------------------------------------
// Win32 Window Procedure
// ---------------------------------------------------------------------------

unsafe extern "system" fn main_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ACTIVATE => {
            let state = wparam.0 & 0xFFFF;
            let minimized = ((wparam.0 >> 16) & 0xFFFF) != 0;
            if state != WA_INACTIVE as usize && !minimized {
                dispatch_main_action(MainAction::WindowActivated);
            }
        }
        WM_NCCALCSIZE => {
            if wparam.0 != 0 {
                let params = &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS);
                let dpi = window_dpi(hwnd);
                let pad = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                let fx = GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + pad;
                let fy = GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + pad;
                params.rgrc[0].left += fx;
                params.rgrc[0].right -= fx;
                params.rgrc[0].bottom -= fy;
                if IsZoomed(hwnd).as_bool() {
                    params.rgrc[0].top += fy;
                }
                return LRESULT(0);
            }
        }
        WM_NCHITTEST => {
            let def = DefWindowProcW(hwnd, msg, wparam, lparam);
            if def.0 != HTCLIENT as isize {
                return def;
            }
            let sx = (lparam.0 & 0xFFFF) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut pt = POINT { x: sx, y: sy };
            let _ = ScreenToClient(hwnd, &mut pt);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let dpi = window_dpi(hwnd);
            if !IsZoomed(hwnd).as_bool() {
                let top_edge = scale_px(6, dpi);
                let corner_x = scale_px(10, dpi);
                if pt.y >= 0 && pt.y < top_edge {
                    if pt.x < corner_x {
                        return LRESULT(HTTOPLEFT as isize);
                    }
                    if pt.x >= rc.right - corner_x {
                        return LRESULT(HTTOPRIGHT as isize);
                    }
                    return LRESULT(HTTOP as isize);
                }
            }
            let drag_band_h = scale_px(52, dpi);
            if pt.y >= 0 && pt.y < drag_band_h {
                let hit = MAIN_INST.with(|c| {
                    c.try_borrow().ok().and_then(|b| {
                        b.as_ref().and_then(|m| m.hit_test(pt.x as f32, pt.y as f32))
                    })
                });
                match hit {
                    Some(MainHit::WinMaxBtn) => return LRESULT(HTMAXBUTTON as isize),
                    None => return LRESULT(HTCAPTION as isize),
                    Some(_) => {}
                }
            }
            return LRESULT(HTCLIENT as isize);
        }
        WM_NCMOUSEMOVE => {
            if wparam.0 == HTMAXBUTTON as usize {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE | TME_NONCLIENT,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
                MAIN_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(m) = b.as_mut() {
                            if m.hover != Some(MainHit::WinMaxBtn) {
                                m.hover = Some(MainHit::WinMaxBtn);
                                m.arm_tooltip_for_hover();
                                m.ensure_anim_running();
                                m.repaint();
                            }
                        }
                    }
                });
                return LRESULT(0);
            }
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        if m.hover.is_some() {
                            m.clear_tooltip();
                            m.hover = None;
                            m.ensure_anim_running();
                            m.repaint();
                        }
                    }
                }
            });
        }
        WM_NCMOUSELEAVE => {
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        let had = m.hover == Some(MainHit::WinMaxBtn)
                            || m.pressed == Some(MainHit::WinMaxBtn)
                            || m.tooltip_ready;
                        m.clear_tooltip();
                        if m.hover == Some(MainHit::WinMaxBtn) {
                            m.hover = None;
                        }
                        if m.pressed == Some(MainHit::WinMaxBtn) {
                            m.pressed = None;
                        }
                        if !m.hover_t.is_empty() {
                            m.ensure_anim_running();
                        }
                        if had {
                            m.repaint();
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_NCLBUTTONDOWN => {
            if wparam.0 == HTMAXBUTTON as usize {
                MAIN_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(m) = b.as_mut() {
                            m.clear_tooltip();
                            m.pressed = Some(MainHit::WinMaxBtn);
                            m.repaint();
                        }
                    }
                });
                return LRESULT(0);
            }
        }
        WM_NCLBUTTONUP => {
            if wparam.0 == HTMAXBUTTON as usize {
                let do_toggle = MAIN_INST.with(|c| {
                    c.try_borrow_mut()
                        .ok()
                        .and_then(|mut b| {
                            b.as_mut().map(|m| {
                                let matched = m.pressed.take() == Some(MainHit::WinMaxBtn);
                                m.repaint();
                                matched
                            })
                        })
                        .unwrap_or(false)
                });
                if do_toggle {
                    let zoomed = IsZoomed(hwnd).as_bool();
                    let _ = ShowWindow(hwnd, if zoomed { SW_RESTORE } else { SW_MAXIMIZE });
                }
                return LRESULT(0);
            }
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        if m.pressed == Some(MainHit::WinMaxBtn) {
                            m.pressed = None;
                            m.repaint();
                        }
                    }
                }
            });
        }
        WM_CAPTURECHANGED => {
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        let had_drag = m.scroll_drag.take().is_some();
                        let had_pressed = m.pressed.take().is_some();
                        if had_drag || had_pressed {
                            m.repaint();
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_APP_EVENT => {
            dispatch_main_action(MainAction::DrainAppEvents);
            return LRESULT(0);
        }
        WM_TIMER => {
            if wparam.0 == TIMER_MAIN_ANIM {
                MAIN_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(m) = b.as_mut() {
                            m.step_animations();
                        }
                    }
                });
                return LRESULT(0);
            }
            if wparam.0 == TIMER_MAIN_TOOLTIP {
                MAIN_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(m) = b.as_mut() {
                            let _ = KillTimer(m.hwnd, TIMER_MAIN_TOOLTIP);
                            if m.scroll_drag.is_none()
                                && m.pressed.is_none()
                                && m.hover.is_some_and(|h| {
                                    main_hit_tooltip(h, &m.state, m.cloud_key_visible).is_some()
                                })
                            {
                                m.tooltip_ready = true;
                                m.repaint();
                            }
                        }
                    }
                });
                return LRESULT(0);
            }
            if wparam.0 == TIMER_PREVIEW_FLUSH {
                MAIN_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(m) = b.as_mut() {
                            m.result_flush_pending = false;
                            let _ = KillTimer(m.hwnd, TIMER_PREVIEW_FLUSH);
                            if m.state.result_preview_active && !m.state.settings_open {
                                m.flush_result_preview_now();
                            }
                        }
                    }
                });
                return LRESULT(0);
            }
            dispatch_main_action(MainAction::Timer(wparam.0));
            return LRESULT(0);
        }
        WM_CLOSE => {
            dispatch_main_action(MainAction::HideToTray);
            return LRESULT(0);
        }
        WM_QUERYENDSESSION => {
            return LRESULT(1);
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                dispatch_main_action(MainAction::SessionEnding);
            }
            return LRESULT(0);
        }
        WM_DROPFILES => {
            let hdrop = HDROP(wparam.0 as _);
            let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
            let mut dropped: Option<PathBuf> = None;
            if count > 0 {
                let need = DragQueryFileW(hdrop, 0, None);
                if need > 0 {
                    let mut buf = vec![0u16; (need as usize) + 1];
                    let got = DragQueryFileW(hdrop, 0, Some(&mut buf));
                    if got > 0 {
                        let s = String::from_utf16_lossy(&buf[..got as usize]);
                        dropped = Some(PathBuf::from(s));
                    }
                }
            }
            DragFinish(hdrop);
            if let Some(path) = dropped {
                dispatch_main_action(MainAction::TranslateDocument(Some(path)));
            }
            return LRESULT(0);
        }
        WM_SETTINGCHANGE => {
            dispatch_main_action(MainAction::ThemeChanged);
            return LRESULT(0);
        }
        WM_GETMINMAXINFO => {
            let mmi = &mut *(lparam.0 as *mut MINMAXINFO);
            let dpi = window_dpi(hwnd);
            mmi.ptMinTrackSize.x = scale_px(680, dpi);
            mmi.ptMinTrackSize.y = scale_px(400, dpi);
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            let suggested = *(lparam.0 as *const RECT);
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        m.dpi = new_dpi.max(72);
                        let _ = DeleteObject(HGDIOBJ(m.edit_font.0));
                        m.edit_font = make_ui_font(m.dpi, 10);
                        for ed in [m.cloud_url_edit, m.cloud_model_edit, m.cloud_key_edit] {
                            SendMessageW(ed, WM_SETFONT, WPARAM(m.edit_font.0 as usize), LPARAM(1));
                        }
                        m.surface.discard();
                    }
                }
            });
            let _ = SetWindowPos(
                hwnd,
                HWND::default(),
                suggested.left,
                suggested.top,
                suggested.right - suggested.left,
                suggested.bottom - suggested.top,
                SWP_NOZORDER | SWP_FRAMECHANGED,
            );
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        m.layout();
                        m.repaint();
                    }
                }
            });
            return LRESULT(0);
        }
        WM_SIZE => {
            let w = (lparam.0 & 0xFFFF) as u32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
            if w > 0 && h > 0 {
                let mut in_settings = false;
                MAIN_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(m) = b.as_mut() {
                            m.surface.resize(w, h);
                            m.layout();
                            m.repaint();
                            in_settings = m.state.settings_open;
                        }
                    }
                });
                if in_settings {
                    let _ = RedrawWindow(
                        hwnd,
                        None,
                        None,
                        RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW,
                    );
                }
                notify_window_geometry(hwnd);
            }
            return LRESULT(0);
        }
        WM_MOVE => {
            MAIN_INST.with(|c| {
                if let Ok(b) = c.try_borrow() {
                    if let Some(m) = b.as_ref() {
                        m.notify_preview_window_moved();
                    }
                }
            });
            notify_window_geometry(hwnd);
            return LRESULT(0);
        }
        WM_WINDOWPOSCHANGED => {
            MAIN_INST.with(|c| {
                if let Ok(b) = c.try_borrow() {
                    if let Some(m) = b.as_ref() {
                        m.notify_preview_window_moved();
                    }
                }
            });
            // Fall through to DefWindowProcW so WM_SIZE and WM_MOVE are still delivered.
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as _);
            let brush = MAIN_INST.with(|c| {
                c.try_borrow().ok().and_then(|b| {
                    b.as_ref().map(|m| {
                        SetTextColor(hdc, COLORREF(rgb_to_colorref(m.state.palette.ink)));
                        SetBkColor(hdc, COLORREF(rgb_to_colorref(m.state.palette.card)));
                        m.edit_brush
                    })
                })
            });
            if let Some(b) = brush {
                return LRESULT(b.0 as isize);
            }
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as u16;
            let code = ((wparam.0 >> 16) & 0xFFFF) as u16;
            if id == 101 && code == EN_CHANGE {
                // EN_CHANGE from source RichEdit (skip if re-entrant during programmatic set_source_text)
                MAIN_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(m) = b.as_mut() {
                            let txt = m.source_box.get_text();
                            m.state.source_chars = txt.chars().count();
                            m.state.source_has_formula_or_table = has_complex_formula_or_table(&txt);
                            m.repaint();
                        }
                    }
                });
            } else if matches!(id, ID_CLOUD_URL | ID_CLOUD_MODEL | ID_CLOUD_KEY)
                && (code == EN_SETFOCUS || code == EN_KILLFOCUS)
            {
                let idx = (id - ID_CLOUD_URL) as usize;
                MAIN_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(m) = b.as_mut() {
                            let next = if code == EN_SETFOCUS {
                                Some(idx)
                            } else if m.focused_cloud_edit == Some(idx) {
                                None
                            } else {
                                m.focused_cloud_edit
                            };
                            if next != m.focused_cloud_edit {
                                m.focused_cloud_edit = next;
                                m.repaint();
                            }
                        }
                    }
                });
            }
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            if wparam.0 == VK_ESCAPE.0 as usize {
                let in_settings = MAIN_INST.with(|c| {
                    c.try_borrow()
                        .ok()
                        .is_some_and(|b| b.as_ref().is_some_and(|m| m.state.settings_open))
                });
                if in_settings {
                    MAIN_INST.with(|c| {
                        if let Ok(mut b) = c.try_borrow_mut() {
                            if let Some(m) = b.as_mut() {
                                m.clear_tooltip();
                                m.hover = None;
                                m.reset_cloud_key_visibility();
                                m.state.settings_open = false;
                                m.resume_active_previews();
                                m.layout();
                                m.repaint();
                            }
                        }
                    });
                } else {
                    dispatch_main_action(MainAction::HideToTray);
                }
                return LRESULT(0);
            }
            if wparam.0 == VK_RETURN.0 as usize
                && ((GetKeyState(VK_CONTROL.0 as i32) as u16) & 0x8000) != 0
            {
                dispatch_main_action(MainAction::Translate);
                return LRESULT(0);
            }
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        m.paint(hdc);
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            let hit_code = (lparam.0 & 0xFFFF) as u32;
            if hit_code == HTCLIENT || hit_code == HTMAXBUTTON {
                let is_btn = MAIN_INST.with(|c| {
                    c.try_borrow()
                        .ok()
                        .is_some_and(|b| b.as_ref().is_some_and(|m| m.hover.is_some()))
                });
                if is_btn {
                    if let Ok(cur) = LoadCursorW(None, IDC_HAND) {
                        SetCursor(cur);
                        return LRESULT(1);
                    }
                }
            }
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut tme);
            let mut settings_scrolled = false;
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        if let Some((kind, tr)) = m.scroll_drag {
                            m.clear_tooltip();
                            let h_tr = (tr.bottom - tr.top).max(1.0);
                            let frac = ((y - tr.top) / h_tr).clamp(0.0, 1.0);
                            if kind == MainHit::SourceScroll {
                                m.source_box.scroll_to_fraction(frac);
                            } else if kind == MainHit::ResultScroll {
                                m.result_box.scroll_to_fraction(frac);
                            } else if kind == MainHit::SettingsScroll {
                                m.settings_scroll_y = (frac * m.settings_max_scroll)
                                    .clamp(0.0, m.settings_max_scroll);
                                m.layout();
                                settings_scrolled = true;
                            }
                            m.repaint();
                            return;
                        }
                        let next = m.hit_test(x, y);
                        if next != m.hover {
                            m.hover = next;
                            m.arm_tooltip_for_hover();
                            m.ensure_anim_running();
                            m.repaint();
                        }
                    }
                }
            });
            if settings_scrolled {
                let _ = RedrawWindow(
                    hwnd,
                    None,
                    None,
                    RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW,
                );
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        let had_visual =
                            m.hover.is_some() || m.tooltip_ready || !m.hover_t.is_empty();
                        m.clear_tooltip();
                        m.hover = None;
                        if !m.hover_t.is_empty() {
                            m.ensure_anim_running();
                        }
                        if had_visual {
                            m.repaint();
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            let sx = (lparam.0 & 0xFFFF) as i16 as i32;
            let sy_scr = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut pt = POINT { x: sx, y: sy_scr };
            let _ = ScreenToClient(hwnd, &mut pt);
            let mut settings_scrolled = false;
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        let had_tip = m.tooltip_ready;
                        m.clear_tooltip();
                        let mut repainted = false;
                        if m.state.settings_open {
                            if m.settings_max_scroll > 0.5 {
                                let step = (delta as f32 / 120.0) * 44.0;
                                let next = (m.settings_scroll_y - step)
                                    .clamp(0.0, m.settings_max_scroll);
                                if (next - m.settings_scroll_y).abs() > 0.1 {
                                    m.settings_scroll_y = next;
                                    m.layout();
                                    m.repaint();
                                    repainted = true;
                                    settings_scrolled = true;
                                }
                            }
                        } else {
                            let mut rc = RECT::default();
                            let _ = GetClientRect(hwnd, &mut rc);
                            let mid_x = (rc.right - rc.left) / 2;
                            let changed = if pt.x <= mid_x {
                                if m.source_showing_webview() {
                                    false
                                } else {
                                    m.source_box.scroll_by_wheel(delta)
                                }
                            } else if m.result_showing_webview() {
                                false
                            } else {
                                m.result_box.scroll_by_wheel(delta)
                            };
                            if changed {
                                m.repaint();
                                repainted = true;
                            }
                        }
                        if had_tip && !repainted {
                            m.repaint();
                        }
                    }
                }
            });
            if settings_scrolled {
                let _ = RedrawWindow(
                    hwnd,
                    None,
                    None,
                    RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW,
                );
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let mut settings_scrolled = false;
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        m.clear_tooltip();
                        let hit = m.hit_test(x, y);
                        m.pressed = hit;
                        if matches!(
                            hit,
                            Some(
                                MainHit::SourceScroll
                                    | MainHit::ResultScroll
                                    | MainHit::SettingsScroll
                            )
                        ) {
                            let kind = hit.unwrap();
                            let tr_opt = match kind {
                                MainHit::SourceScroll => m.src_scroll_track,
                                MainHit::ResultScroll => m.res_scroll_track,
                                MainHit::SettingsScroll => m.settings_scroll_track,
                                _ => None,
                            };
                            if let Some(tr) = tr_opt {
                                let h_tr = (tr.bottom - tr.top).max(1.0);
                                let frac = ((y - tr.top) / h_tr).clamp(0.0, 1.0);
                                if kind == MainHit::SourceScroll {
                                    m.source_box.scroll_to_fraction(frac);
                                } else if kind == MainHit::ResultScroll {
                                    m.result_box.scroll_to_fraction(frac);
                                } else if kind == MainHit::SettingsScroll {
                                    m.settings_scroll_y = (frac * m.settings_max_scroll)
                                        .clamp(0.0, m.settings_max_scroll);
                                    m.layout();
                                    settings_scrolled = true;
                                }
                                m.scroll_drag = Some((kind, tr));
                                SetCapture(hwnd);
                            }
                        }
                        m.repaint();
                    }
                }
            });
            if settings_scrolled {
                let _ = RedrawWindow(
                    hwnd,
                    None,
                    None,
                    RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW,
                );
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let ended_scroll = MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        if m.scroll_drag.take().is_some() {
                            m.pressed = None;
                            m.repaint();
                            return true;
                        }
                    }
                }
                false
            });
            if ended_scroll {
                let _ = ReleaseCapture();
                return LRESULT(0);
            }
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let action = handle_main_click(x, y);
            if let Some(act) = action {
                dispatch_main_action(act);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn handle_main_click(x: f32, y: f32) -> Option<MainAction> {
    let mut act: Option<MainAction> = None;
    type PendingMainMenu = Option<(HWND, D2D_RECT_F, MainHit, Vec<(String, bool)>)>;
    let mut pending_menu: PendingMainMenu = None;
    let mut pending_lang_codes: Vec<Option<&'static str>> = Vec::new();

    MAIN_INST.with(|c| {
        let Ok(mut borrow) = c.try_borrow_mut() else {
            return;
        };
        let Some(m) = borrow.as_mut() else { return };
        let prev = m.pressed.take();
        let hit_box = m.hits.iter().rev().find(|hb| hb.contains(x, y)).copied();
        let hit = hit_box.map(|hb| hb.id);
        if prev.is_none() || prev != hit {
            m.repaint();
            return;
        }
        let anchor = hit_box.unwrap().rect;
        match hit.unwrap() {
            MainHit::WinMinBtn => unsafe {
                let _ = ShowWindow(m.hwnd, SW_MINIMIZE);
            },
            MainHit::WinMaxBtn => unsafe {
                let zoomed = IsZoomed(m.hwnd).as_bool();
                let _ = ShowWindow(m.hwnd, if zoomed { SW_RESTORE } else { SW_MAXIMIZE });
            },
            MainHit::WinCloseBtn => act = Some(MainAction::HideToTray),
            MainHit::LangPicker => {
                let (items, codes) = build_main_lang_menu(
                    &m.state.recent_target_languages,
                    &m.state.target_code,
                );
                pending_lang_codes = codes;
                pending_menu = Some((m.hwnd, anchor, MainHit::LangPicker, items));
            }
            MainHit::TonePicker => {
                let cur = TranslationTone::from_code(&m.state.preferences.tone).code();
                let items: Vec<(String, bool)> = TONE_CHOICES
                    .iter()
                    .map(|&(code, label)| (label.to_string(), code == cur))
                    .collect();
                pending_menu = Some((m.hwnd, anchor, MainHit::TonePicker, items));
            }
            MainHit::EnginePill => {
                let is_cloud = m.state.model_settings.backend == "cloud";
                let load_lbl = if is_cloud {
                    "配置云端 API…"
                } else if m.state.model_state == "ready" {
                    "重新加载本地模型"
                } else {
                    "加载本地模型"
                };
                let mut items: Vec<(String, bool)> = vec![
                    (format!("{} · {}", m.state.model_detail_name, m.state.model_detail_device), true),
                    ("---".into(), false),
                    (load_lbl.into(), false),
                ];
                if !is_cloud && m.state.model_state == "ready" {
                    items.push(("卸载释放本地模型".into(), false));
                }
                items.push(("本地模型管理与下载…".into(), false));
                items.push(("打开模型与提示词设置".into(), false));
                pending_menu = Some((m.hwnd, anchor, MainHit::EnginePill, items));
            }
            MainHit::VocabBtn | MainHit::OpenVocabBtn => act = Some(MainAction::OpenVocabReview),
            MainHit::HistoryBtn | MainHit::OpenHistoryBtn => act = Some(MainAction::OpenHistory),
            MainHit::SettingsBtn => {
                m.clear_tooltip();
                m.hover = None;
                m.hover_t.clear();
                m.seed_toggle_targets();
                m.state.settings_open = true;
                m.settings_scroll_y = 0.0;
                m.layout();
            }
            MainHit::BackBtn => {
                m.clear_tooltip();
                m.hover = None;
                m.hover_t.clear();
                m.reset_cloud_key_visibility();
                m.state.settings_open = false;
                m.resume_active_previews();
                m.settings_scroll_y = 0.0;
                m.layout();
            }
            MainHit::NavModel => {
                m.clear_tooltip();
                m.hover = None;
                m.hover_t.clear();
                m.state.section = SettingsSection::Model;
                m.settings_scroll_y = 0.0;
                m.layout();
            }
            MainHit::NavDisplay => {
                m.clear_tooltip();
                m.hover = None;
                m.hover_t.clear();
                m.seed_toggle_targets();
                m.state.section = SettingsSection::Display;
                m.settings_scroll_y = 0.0;
                m.layout();
            }
            MainHit::NavInteraction => {
                m.clear_tooltip();
                m.hover = None;
                m.hover_t.clear();
                m.seed_toggle_targets();
                m.state.section = SettingsSection::Interaction;
                m.settings_scroll_y = 0.0;
                m.layout();
            }
            MainHit::NavData => {
                m.clear_tooltip();
                m.hover = None;
                m.hover_t.clear();
                m.seed_toggle_targets();
                m.state.section = SettingsSection::Data;
                m.settings_scroll_y = 0.0;
                m.layout();
            }
            MainHit::NavAbout => {
                m.clear_tooltip();
                m.hover = None;
                m.hover_t.clear();
                m.seed_toggle_targets();
                m.state.section = SettingsSection::About;
                m.settings_scroll_y = 0.0;
                m.layout();
            }
            MainHit::ExitBtn => act = Some(MainAction::ExitApp),
            MainHit::PolishBtn => {
                let items: Vec<(String, bool)> = POLISH_CHOICES
                    .iter()
                    .map(|&(_code, label)| (label.to_string(), false))
                    .collect();
                pending_menu = Some((m.hwnd, anchor, MainHit::PolishBtn, items));
            }
            MainHit::SourcePreviewBtn => act = Some(MainAction::ToggleSourcePreview),
            MainHit::ClearSourceBtn => act = Some(MainAction::ClearSource),
            MainHit::EditSourceBtn => act = Some(MainAction::EditMainSource),
            MainHit::SpeakSourceBtn => act = Some(MainAction::SpeakSource),
            MainHit::SwapBtn => act = Some(MainAction::SwapSourceResult),
            MainHit::BackTranslateBtn => act = Some(MainAction::BackTranslate),
            MainHit::PolishDiffBtn => act = Some(MainAction::TogglePolishDiff),
            MainHit::ResultPreviewBtn => act = Some(MainAction::ToggleResultPreview),
            MainHit::FavBtn => act = Some(MainAction::ToggleFavourite),
            MainHit::CopyBtn => act = Some(MainAction::CopyResult),
            MainHit::ScreenshotBtn => act = Some(MainAction::Screenshot),
            MainHit::DocTranslateBtn => act = Some(MainAction::TranslateDocument(None)),
            MainHit::AlignedBtn => act = Some(MainAction::AlignedReading),
            MainHit::WordCardBtn => act = Some(MainAction::WordCard),
            MainHit::CompareBtn => act = Some(MainAction::CompareReview),
            MainHit::SpeakBtn => act = Some(MainAction::SpeakTranslation),
            MainHit::StopSpeakBtn => act = Some(MainAction::StopSpeech),
            MainHit::CancelBtn => act = Some(MainAction::CancelTranslation),
            MainHit::TranslateBtn => act = Some(MainAction::Translate),

            // Settings: Model
            MainHit::ProfilePicker => {
                let items: Vec<(String, bool)> = m
                    .state
                    .profiles
                    .iter()
                    .map(|p| (p.clone(), *p == m.state.active_profile))
                    .collect();
                pending_menu = Some((m.hwnd, anchor, MainHit::ProfilePicker, items));
            }
            MainHit::ProfileSaveAs => act = Some(MainAction::SaveAsProfile),
            MainHit::ProfileRename => act = Some(MainAction::RenameProfile),
            MainHit::ProfileDelete => act = Some(MainAction::DeleteProfile),
            MainHit::SegLocal => act = Some(MainAction::SelectBackend("local".into())),
            MainHit::SegCloud => act = Some(MainAction::SelectBackend("cloud".into())),
            MainHit::BrowseModel => act = Some(MainAction::BrowseLocalModel),
            MainHit::ManageModels => act = Some(MainAction::OpenModelManager),
            MainHit::DevAuto => act = Some(MainAction::SelectInferenceDevice("auto".into())),
            MainHit::DevCpu => act = Some(MainAction::SelectInferenceDevice("cpu".into())),
            MainHit::ModelLoadBtn => act = Some(MainAction::ModelLoadOrReload),
            MainHit::ModelUnloadBtn => act = Some(MainAction::ModelUnload),
            MainHit::CloudPresetBtn => {
                let cur_url = get_edit_text(m.cloud_url_edit);
                let items: Vec<(String, bool)> = PROVIDER_PRESETS
                    .iter()
                    .map(|p| (format!("{}  ({})", p.name, p.default_model), cur_url.trim().eq_ignore_ascii_case(p.base_url)))
                    .collect();
                pending_menu = Some((m.hwnd, anchor, MainHit::CloudPresetBtn, items));
            }
            MainHit::CloudFetchModelsBtn => {
                act = Some(MainAction::FetchCloudModels {
                    base_url: get_edit_text(m.cloud_url_edit),
                    api_key: get_edit_text(m.cloud_key_edit),
                });
            }
            MainHit::CloudKeyEyeBtn => {
                m.cloud_key_visible = !m.cloud_key_visible;
                m.clear_tooltip();
                let ch: usize = if m.cloud_key_visible { 0 } else { 0x25CF };
                unsafe {
                    SendMessageW(
                        m.cloud_key_edit,
                        EM_SETPASSWORDCHAR,
                        WPARAM(ch),
                        LPARAM(0),
                    );
                    let _ = InvalidateRect(m.cloud_key_edit, None, true);
                }
            }
            MainHit::CloudTestBtn => {
                act = Some(MainAction::TestCloud {
                    base_url: get_edit_text(m.cloud_url_edit),
                    model: get_edit_text(m.cloud_model_edit),
                    api_key: get_edit_text(m.cloud_key_edit),
                });
            }
            MainHit::CloudSaveBtn => {
                act = Some(MainAction::SaveCloud {
                    base_url: get_edit_text(m.cloud_url_edit),
                    model: get_edit_text(m.cloud_model_edit),
                    api_key: get_edit_text(m.cloud_key_edit),
                });
            }
            MainHit::EditPromptBtn => act = Some(MainAction::EditPrompt),
            MainHit::EditGlossaryBtn => act = Some(MainAction::EditGlossary),

            // Settings: Display
            MainHit::FontPicker => {
                let items: Vec<(String, bool)> = FONT_CHOICES
                    .iter()
                    .map(|&(label, fam)| (label.to_string(), fam == m.state.display.font_family))
                    .collect();
                pending_menu = Some((m.hwnd, anchor, MainHit::FontPicker, items));
            }
            MainHit::FontSizeMinus => {
                let mut d = m.state.display.clone();
                d.font_size = (d.font_size - 1).max(MIN_FONT_SIZE);
                act = Some(MainAction::UpdateDisplay(d));
            }
            MainHit::FontSizePlus => {
                let mut d = m.state.display.clone();
                d.font_size = (d.font_size + 1).min(MAX_FONT_SIZE);
                act = Some(MainAction::UpdateDisplay(d));
            }
            MainHit::SpacingMinus => {
                let mut d = m.state.display.clone();
                d.spacing = (d.spacing - 1).max(MIN_SPACING);
                act = Some(MainAction::UpdateDisplay(d));
            }
            MainHit::SpacingPlus => {
                let mut d = m.state.display.clone();
                d.spacing = (d.spacing + 1).min(MAX_SPACING);
                act = Some(MainAction::UpdateDisplay(d));
            }
            MainHit::BtnSizeSmall | MainHit::BtnSizeMedium | MainHit::BtnSizeLarge => {
                let mut d = m.state.display.clone();
                d.button_size = match hit.unwrap() {
                    MainHit::BtnSizeSmall => "small",
                    MainHit::BtnSizeLarge => "large",
                    _ => "medium",
                }
                .to_string();
                act = Some(MainAction::UpdateDisplay(d));
            }
            MainHit::ThemeSystem => act = Some(MainAction::SetThemeMode("system".into())),
            MainHit::ThemeLight => act = Some(MainAction::SetThemeMode("light".into())),
            MainHit::ThemeDark => act = Some(MainAction::SetThemeMode("dark".into())),
            MainHit::ToggleMarkdownRender => act = Some(MainAction::ToggleMarkdownRender),
            MainHit::ToggleAutoPreviewFormula => act = Some(MainAction::ToggleAutoPreviewFormula),
            MainHit::DownloadWebView2Btn => {
                act = Some(MainAction::OpenExternal(WEBVIEW2_DOWNLOAD_URL.to_string()));
            }

            // Settings: Interaction & Data & About
            MainHit::EditRulesBtn => act = Some(MainAction::EditInteraction),
            MainHit::ToggleQuickBar => act = Some(MainAction::ToggleQuickBar),
            MainHit::ToggleQuickBarAutoHide => act = Some(MainAction::ToggleQuickBarAutoHide),
            MainHit::ResetQuickBarPosBtn => act = Some(MainAction::ResetQuickBarPosition),
            MainHit::TrayLeftClickPicker => {
                let items: Vec<(String, bool)> = TRAY_LEFT_CLICK_CHOICES
                    .iter()
                    .map(|&(code, lbl)| (lbl.to_string(), code == m.state.preferences.tray_left_click))
                    .collect();
                pending_menu = Some((m.hwnd, anchor, MainHit::TrayLeftClickPicker, items));
            }
            MainHit::TrayMiddleClickPicker => {
                let items: Vec<(String, bool)> = TRAY_MIDDLE_CLICK_CHOICES
                    .iter()
                    .map(|&(code, lbl)| (lbl.to_string(), code == m.state.preferences.tray_middle_click))
                    .collect();
                pending_menu = Some((m.hwnd, anchor, MainHit::TrayMiddleClickPicker, items));
            }
            MainHit::DoubleTapModPicker => {
                let items: Vec<(String, bool)> = DOUBLE_TAP_MOD_CHOICES
                    .iter()
                    .map(|&(code, lbl)| (lbl.to_string(), code == m.state.preferences.double_tap_modifier))
                    .collect();
                pending_menu = Some((m.hwnd, anchor, MainHit::DoubleTapModPicker, items));
            }
            MainHit::DoubleTapActionPicker => {
                let items: Vec<(String, bool)> = DOUBLE_TAP_ACTION_CHOICES
                    .iter()
                    .map(|&(code, lbl)| (lbl.to_string(), code == m.state.preferences.double_tap_action))
                    .collect();
                pending_menu = Some((m.hwnd, anchor, MainHit::DoubleTapActionPicker, items));
            }
            MainHit::MouseX1Picker => {
                let items: Vec<(String, bool)> = MOUSE_XBUTTON_CHOICES
                    .iter()
                    .map(|&(code, lbl)| (lbl.to_string(), code == m.state.preferences.mouse_xbutton1_action))
                    .collect();
                pending_menu = Some((m.hwnd, anchor, MainHit::MouseX1Picker, items));
            }
            MainHit::MouseX2Picker => {
                let items: Vec<(String, bool)> = MOUSE_XBUTTON_CHOICES
                    .iter()
                    .map(|&(code, lbl)| (lbl.to_string(), code == m.state.preferences.mouse_xbutton2_action))
                    .collect();
                pending_menu = Some((m.hwnd, anchor, MainHit::MouseX2Picker, items));
            }
            MainHit::TogglePopup => act = Some(MainAction::TogglePopupEnabled),
            MainHit::ToggleAutoWordCard => act = Some(MainAction::ToggleAutoWordCard),
            MainHit::ToggleStartup => act = Some(MainAction::ToggleStartup),
            MainHit::ToggleHistory => act = Some(MainAction::ToggleHistoryEnabled),
            MainHit::ToggleCache => act = Some(MainAction::ToggleCacheEnabled),
            MainHit::ToggleTm => act = Some(MainAction::ToggleTm),
            MainHit::ClearCacheBtn => act = Some(MainAction::ClearCache),
            MainHit::ClearTmBtn => act = Some(MainAction::ClearTm),
            MainHit::IdlePicker => {
                let opts = [(0, "始终保留"), (5, "5 分钟"), (10, "10 分钟"), (15, "15 分钟"), (30, "30 分钟"), (60, "60 分钟")];
                let items: Vec<(String, bool)> = opts
                    .iter()
                    .map(|&(min, lbl)| (lbl.to_string(), min == m.state.preferences.idle_minutes))
                    .collect();
                pending_menu = Some((m.hwnd, anchor, MainHit::IdlePicker, items));
            }
            MainHit::VisionAuto => act = Some(MainAction::SetVisionMode("auto".into())),
            MainHit::VisionAlways => act = Some(MainAction::SetVisionMode("always".into())),
            MainHit::VisionOff => act = Some(MainAction::SetVisionMode("off".into())),
            MainHit::OcrEngAuto => act = Some(MainAction::SetOcrEngine("auto".into())),
            MainHit::OcrEngWinrt => act = Some(MainAction::SetOcrEngine("winrt".into())),
            MainHit::OcrEngTesseract => act = Some(MainAction::SetOcrEngine("tesseract".into())),
            MainHit::OcrEngPaddleVl => act = Some(MainAction::SetOcrEngine("paddle_vl".into())),
            MainHit::OcrAuto => act = Some(MainAction::SetOcrLayout("auto".into())),
            MainHit::OcrBlock => act = Some(MainAction::SetOcrLayout("block".into())),
            MainHit::OcrSparse => act = Some(MainAction::SetOcrLayout("sparse".into())),
            MainHit::SpeechRate(idx) => {
                if let Some(&(code, _)) = SPEECH_RATES.get(idx) {
                    act = Some(MainAction::SetSpeechRate(code.to_string()));
                }
            }
            MainHit::AvailableUpdateBadge => act = Some(MainAction::OpenAvailableUpdate),
            MainHit::CheckUpdateBtn => act = Some(MainAction::CheckUpdate),
            MainHit::CopyEmailBtn => act = Some(MainAction::CopyContactEmail),
            MainHit::ToggleAutoUpdate => act = Some(MainAction::ToggleAutoCheckUpdates),
            MainHit::MirrorPicker => {
                let cur = m.state.preferences.update_mirror.trim();
                let mut is_preset = false;
                let mut items: Vec<(String, bool)> = UPDATE_MIRROR_PRESETS
                    .iter()
                    .map(|&(url, label)| {
                        let matched = cur.eq_ignore_ascii_case(url);
                        if matched {
                            is_preset = true;
                        }
                        (label.to_string(), matched)
                    })
                    .collect();
                items.push(("---".into(), false));
                items.push(("自定义镜像地址…".into(), !is_preset && !cur.is_empty()));
                pending_menu = Some((m.hwnd, anchor, MainHit::MirrorPicker, items));
            }
            MainHit::CompSource(idx) => {
                if let Some(&(_, _, _, url)) = COMPONENTS.get(idx) {
                    act = Some(MainAction::OpenExternal(url.to_string()));
                }
            }
            MainHit::OpenLicensesBtn => act = Some(MainAction::OpenLicenses(false)),
            MainHit::OpenOcrLicensesBtn => act = Some(MainAction::OpenLicenses(true)),
            MainHit::SourceScroll | MainHit::ResultScroll | MainHit::SettingsScroll => {}
        }
        m.repaint();
    });

    // Show modal popup menu AFTER releasing MAIN_INST borrow so WM_PAINT/WM_TIMER stay re-entrant safe
    if let Some((hwnd, anchor, menu_hit, items)) = pending_menu {
        if let Some(idx) = show_popup_menu_hwnd(hwnd, anchor, &items) {
            MAIN_INST.with(|c| {
                let Ok(mut borrow) = c.try_borrow_mut() else {
                    return;
                };
                let Some(m) = borrow.as_mut() else { return };
                match menu_hit {
                    MainHit::LangPicker => {
                        if let Some(Some(code)) = pending_lang_codes.get(idx).copied() {
                            act = Some(MainAction::ChangeTarget(code.to_string()));
                        }
                    }
                    MainHit::TonePicker => {
                        if let Some(&(code, _)) = TONE_CHOICES.get(idx) {
                            act = Some(MainAction::SelectTone(code.to_string()));
                        }
                    }
                    MainHit::EnginePill => {
                        let is_cloud = m.state.model_settings.backend == "cloud";
                        if idx == 2 {
                            if is_cloud {
                                m.clear_tooltip();
                                m.hover = None;
                                m.state.settings_open = true;
                                m.state.section = SettingsSection::Model;
                                m.settings_scroll_y = 0.0;
                                m.layout();
                            } else {
                                act = Some(MainAction::ModelLoadOrReload);
                            }
                        } else if !is_cloud && m.state.model_state == "ready" && idx == 3 {
                            act = Some(MainAction::ModelUnload);
                        } else if idx == items.len() - 2 {
                            act = Some(MainAction::OpenModelManager);
                        } else if idx == items.len() - 1 {
                            m.clear_tooltip();
                            m.hover = None;
                            m.state.settings_open = true;
                            m.state.section = SettingsSection::Model;
                            m.settings_scroll_y = 0.0;
                            m.layout();
                        }
                    }
                    MainHit::ProfilePicker => {
                        if let Some(name) = m.state.profiles.get(idx).cloned() {
                            if name != m.state.active_profile {
                                m.reset_cloud_key_visibility();
                            }
                            act = Some(MainAction::SelectProfile(name));
                        }
                    }
                    MainHit::FontPicker => {
                        if let Some(&(_, fam)) = FONT_CHOICES.get(idx) {
                            let mut d = m.state.display.clone();
                            d.font_family = fam.to_string();
                            act = Some(MainAction::UpdateDisplay(d));
                        }
                    }
                    MainHit::IdlePicker => {
                        let opts = [0, 5, 10, 15, 30, 60];
                        if let Some(&min) = opts.get(idx) {
                            act = Some(MainAction::SetIdleMinutes(min));
                        }
                    }
                    MainHit::TrayLeftClickPicker => {
                        if let Some(&(code, _)) = TRAY_LEFT_CLICK_CHOICES.get(idx) {
                            act = Some(MainAction::SetTrayLeftClick(code.to_string()));
                        }
                    }
                    MainHit::TrayMiddleClickPicker => {
                        if let Some(&(code, _)) = TRAY_MIDDLE_CLICK_CHOICES.get(idx) {
                            act = Some(MainAction::SetTrayMiddleClick(code.to_string()));
                        }
                    }
                    MainHit::DoubleTapModPicker => {
                        if let Some(&(code, _)) = DOUBLE_TAP_MOD_CHOICES.get(idx) {
                            act = Some(MainAction::SetDoubleTapModifier(code.to_string()));
                        }
                    }
                    MainHit::DoubleTapActionPicker => {
                        if let Some(&(code, _)) = DOUBLE_TAP_ACTION_CHOICES.get(idx) {
                            act = Some(MainAction::SetDoubleTapAction(code.to_string()));
                        }
                    }
                    MainHit::MouseX1Picker => {
                        if let Some(&(code, _)) = MOUSE_XBUTTON_CHOICES.get(idx) {
                            act = Some(MainAction::SetMouseXButton1Action(code.to_string()));
                        }
                    }
                    MainHit::MouseX2Picker => {
                        if let Some(&(code, _)) = MOUSE_XBUTTON_CHOICES.get(idx) {
                            act = Some(MainAction::SetMouseXButton2Action(code.to_string()));
                        }
                    }
                    MainHit::MirrorPicker => {
                        if let Some(&(url, _)) = UPDATE_MIRROR_PRESETS.get(idx) {
                            act = Some(MainAction::SetUpdateMirror(url.to_string()));
                        } else if idx > UPDATE_MIRROR_PRESETS.len() {
                            act = Some(MainAction::EditCustomUpdateMirror);
                        }
                    }
                    MainHit::PolishBtn => {
                        if let Some(&(code, _)) = POLISH_CHOICES.get(idx) {
                            act = Some(MainAction::PolishText(code.to_string()));
                        }
                    }
                    MainHit::CloudPresetBtn => {
                        if let Some(preset) = PROVIDER_PRESETS.get(idx) {
                            set_edit_text(m.cloud_url_edit, preset.base_url);
                            set_edit_text(m.cloud_model_edit, preset.default_model);
                            m.state.cloud_feedback = if preset.requires_key {
                                format!("已填入 {} 预设，请填写 API 密钥后保存。", preset.name)
                            } else {
                                format!("已填入 {} 本地预设，可直接测试连接或保存。", preset.name)
                            };
                            m.state.cloud_feedback_error = false;
                        }
                    }
                    _ => {}
                }
                m.repaint();
            });
        }
    }
    act
}

fn notify_window_geometry(hwnd: HWND) {
    unsafe {
        if !windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd).as_bool() {
            return;
        }
        let mut wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if GetWindowPlacement(hwnd, &mut wp).is_err() {
            return;
        }
        let maximized = wp.showCmd == SW_MAXIMIZE.0 as u32;
        let rc = wp.rcNormalPosition;
        let dpi = window_dpi(hwnd).max(72);
        let wl = (((rc.right - rc.left) as f64) * 96.0 / (dpi as f64)).round() as i32;
        let hl = (((rc.bottom - rc.top) as f64) * 96.0 / (dpi as f64)).round() as i32;
        if wl >= 650 && hl >= 360 {
            dispatch_main_action(MainAction::WindowGeometryChanged {
                x: rc.left,
                y: rc.top,
                width_logical: wl,
                height_logical: hl,
                maximized,
            });
        }
    }
}

fn main_hit_tooltip(
    hit: MainHit,
    st: &MainViewState,
    cloud_key_visible: bool,
) -> Option<&'static str> {
    match hit {
        MainHit::WinMinBtn => Some("最小化"),
        MainHit::WinMaxBtn => Some("最大化 / 还原"),
        MainHit::WinCloseBtn => Some("隐藏到托盘"),
        MainHit::LangPicker => Some("切换目标语言"),
        MainHit::TonePicker => Some("切换译文风格"),
        MainHit::AvailableUpdateBadge => Some("发现新版本，点击查看更新日志并在线升级"),
        MainHit::EnginePill => Some("切换或管理翻译引擎"),
        MainHit::VocabBtn => Some("生词本闪卡复习"),
        MainHit::HistoryBtn => Some("历史与收藏"),
        MainHit::SettingsBtn => Some(if st.available_update.is_some() {
            "设置（有新版本可用）"
        } else {
            "设置"
        }),
        MainHit::MirrorPicker => Some("选择 GitHub 直连或加速镜像源"),
        MainHit::PolishBtn => Some("AI 写作润色"),
        MainHit::SourcePreviewBtn => Some(if st.source_preview_active {
            "切回原文源码（可编辑）"
        } else {
            "离线 KaTeX 渲染预览原文公式与表格"
        }),
        MainHit::ClearSourceBtn => Some("清空原文"),
        MainHit::EditSourceBtn => Some("校正原文文本"),
        MainHit::SpeakSourceBtn => Some("朗读原文"),
        MainHit::SwapBtn => Some("互换语言与译文"),
        MainHit::BackTranslateBtn => Some("回译核对"),
        MainHit::PolishDiffBtn => Some(if st.polish_diff_enabled {
            "关闭差异对比（显示纯净润色结果）"
        } else {
            "开启差异对比（高亮增删改）"
        }),
        MainHit::ResultPreviewBtn => Some(if st.result_preview_active {
            "切回 Markdown / LaTeX 源码"
        } else {
            "离线 KaTeX 渲染预览公式、表格与 Markdown"
        }),
        MainHit::DownloadWebView2Btn => Some("打开 Microsoft Edge WebView2 官方下载页"),
        MainHit::FavBtn => Some(if st.is_favourite {
            "取消收藏"
        } else {
            "收藏译文"
        }),
        MainHit::CopyBtn => Some(if st.copied_feedback {
            "已复制译文"
        } else {
            "复制译文"
        }),
        MainHit::SpeakBtn => Some("朗读译文"),
        MainHit::StopSpeakBtn => Some("停止朗读"),
        MainHit::CloudKeyEyeBtn => Some(if cloud_key_visible {
            "隐藏 API 密钥"
        } else {
            "显示 API 密钥"
        }),
        MainHit::ThemeSystem => Some("切换明暗主题（跟随系统）"),
        MainHit::ThemeLight => Some("切换浅色主题"),
        MainHit::ThemeDark => Some("切换深色主题"),
        MainHit::ResetQuickBarPosBtn => Some("将悬浮快捷栏重置回主屏右下默认位置"),
        MainHit::TrayLeftClickPicker => Some("设置左键单击托盘图标执行的动作"),
        MainHit::TrayMiddleClickPicker => Some("设置中键单击托盘图标执行的动作"),
        MainHit::DoubleTapModPicker => Some("设置快速双击触发动作的修饰键"),
        MainHit::DoubleTapActionPicker => Some("设置双击修饰键后执行的快捷功能"),
        MainHit::MouseX1Picker => Some("设置鼠标侧键 1 (X1) 的快捷动作"),
        MainHit::MouseX2Picker => Some("设置鼠标侧键 2 (X2) 的快捷动作"),
        _ => None,
    }
}

fn build_main_lang_menu(
    recent: &[String],
    current_code: &str,
) -> (Vec<(String, bool)>, Vec<Option<&'static str>>) {
    let recent_items = recent_target_language_items(recent);
    let mut items = Vec::with_capacity(TARGET_LANGUAGES.len() + recent_items.len() + 1);
    let mut codes = Vec::with_capacity(TARGET_LANGUAGES.len() + recent_items.len() + 1);

    if !recent_items.is_empty() {
        for &(code, label) in &recent_items {
            items.push((label.to_string(), code == current_code));
            codes.push(Some(code));
        }
        items.push(("---".to_string(), false));
        codes.push(None);
    }

    for &(code, label) in TARGET_LANGUAGES {
        items.push((label.to_string(), code == current_code));
        codes.push(Some(code));
    }

    (items, codes)
}

fn handle_inline_preview_event(is_source: bool, ev: PreviewHostEvent) {
    match ev {
        PreviewHostEvent::Ready => {
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        if is_source {
                            m.source_preview_ready = true;
                            if !m.source_showing_webview() {
                                if let Some(ref mut wv) = m.source_preview {
                                    wv.suspend();
                                }
                            }
                        } else {
                            m.result_preview_ready = true;
                            if !m.result_showing_webview() {
                                let keep_warm = m.state.translating
                                    && m.window_is_visible()
                                    && !m.state.settings_open;
                                if let Some(ref mut wv) = m.result_preview {
                                    wv.set_visible(false);
                                    if !keep_warm {
                                        wv.suspend();
                                    }
                                }
                            }
                        }
                        m.layout();
                        m.repaint();
                    }
                }
            });
        }
        PreviewHostEvent::InitFailed(msg) => {
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        if is_source {
                            m.source_preview_failed = Some(msg.clone());
                            m.source_preview_ready = false;
                            m.state.source_preview_active = false;
                        } else {
                            m.result_preview_failed = Some(msg.clone());
                            m.result_preview_ready = false;
                            m.state.result_preview_active = false;
                        }
                        m.layout();
                        m.repaint();
                    }
                }
            });
            dispatch_main_action(MainAction::PreviewFallbackHint(msg));
        }
        PreviewHostEvent::EscapePressed => {
            let closed_settings = MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        if m.state.settings_open {
                            m.clear_tooltip();
                            m.hover = None;
                            m.reset_cloud_key_visibility();
                            m.state.settings_open = false;
                            m.resume_active_previews();
                            m.layout();
                            m.repaint();
                            return true;
                        }
                    }
                }
                false
            });
            if !closed_settings {
                dispatch_main_action(MainAction::HideToTray);
            }
        }
        PreviewHostEvent::SubmitShortcut => {
            dispatch_main_action(MainAction::Translate);
        }
        PreviewHostEvent::CopyText(text) => {
            dispatch_main_action(MainAction::PreviewCopyText(text));
        }
        PreviewHostEvent::OpenExternalUrl(url) => {
            dispatch_main_action(MainAction::OpenExternal(url));
        }
        PreviewHostEvent::HeightChanged(_) => {}
    }
}

fn dispatch_main_action(act: MainAction) {
    let cb = MAIN_INST.with(|c| {
        c.try_borrow_mut()
            .ok()
            .and_then(|mut b| b.as_mut().and_then(|m| m.on_action.take()))
    });
    if let Some(f) = cb {
        f(act);
        MAIN_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(m) = b.as_mut() {
                    if m.on_action.is_none() {
                        m.on_action = Some(f);
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_lang_menu_pins_recent_items_and_maps_indices_accurately() {
        let (empty_items, empty_codes) = build_main_lang_menu(&[], "zh");
        assert_eq!(empty_items.len(), TARGET_LANGUAGES.len());
        assert_eq!(empty_codes.len(), TARGET_LANGUAGES.len());
        assert!(!empty_items.iter().any(|(l, _)| l == "---"));
        assert_eq!(empty_codes[0], Some("auto"));

        let recent = vec![
            "ja".to_string(),
            "en".to_string(),
            "invalid".to_string(),
            "ja".to_string(),
            "fr".to_string(),
            "de".to_string(),
            "ko".to_string(),
            "ru".to_string(),
        ];
        let (items, codes) = build_main_lang_menu(&recent, "en");
        // 5 valid deduped MRU + 1 separator + 39 full languages
        assert_eq!(items.len(), 5 + 1 + TARGET_LANGUAGES.len());
        assert_eq!(codes.len(), items.len());
        assert_eq!(codes[0], Some("ja"));
        assert_eq!(codes[1], Some("en"));
        assert!(items[1].1, "current target code should be checked in recent section");
        assert_eq!(codes[4], Some("ko"));
        assert_eq!(items[5].0, "---");
        assert_eq!(codes[5], None);
        assert_eq!(codes[6], Some(TARGET_LANGUAGES[0].0));
        assert_eq!(codes.last().copied().flatten(), Some(TARGET_LANGUAGES.last().unwrap().0));
    }

    #[test]
    fn main_window_tooltip_labels_cover_icon_and_eye_buttons() {
        let st = MainViewState {
            palette: Palette::for_dark(false),
            target_code: "zh".into(),
            recent_target_languages: Vec::new(),
            model_state: "idle".into(),
            model_pill_label: String::new(),
            model_detail_name: String::new(),
            model_detail_device: String::new(),
            result_badge: String::new(),
            status_text: String::new(),
            status_is_error: false,
            status_is_success: false,
            translating: false,
            has_result: true,
            has_segments: false,
            is_polish_result: false,
            polish_diff_enabled: true,
            result_can_preview: false,
            result_preview_active: false,
            result_has_formula_or_table: false,
            source_preview_active: false,
            source_has_formula_or_table: false,
            webview2_version: None,
            is_favourite: false,
            copied_feedback: false,
            source_chars: 5,
            glossary_hits: 0,
            vocab_due_count: 0,
            tm_entry_count: 0,
            settings_open: false,
            section: SettingsSection::Model,
            profiles: Vec::new(),
            active_profile: String::new(),
            model_settings: ModelSettings::default(),
            inference_device: "auto".into(),
            cloud_feedback: String::new(),
            cloud_feedback_error: false,
            cloud_testing: false,
            cloud_fetching_models: false,
            checking_update: false,
            available_update: None,
            display: DisplaySettings::default(),
            interaction: InteractionSettings::default(),
            preferences: Preferences::default(),
            glossary: Glossary::default(),
            startup_enabled: false,
        };
        assert_eq!(main_hit_tooltip(MainHit::WinMinBtn, &st, false), Some("最小化"));
        assert_eq!(main_hit_tooltip(MainHit::WinMaxBtn, &st, false), Some("最大化 / 还原"));
        assert_eq!(main_hit_tooltip(MainHit::WinCloseBtn, &st, false), Some("隐藏到托盘"));
        assert_eq!(main_hit_tooltip(MainHit::VocabBtn, &st, false), Some("生词本闪卡复习"));
        assert_eq!(main_hit_tooltip(MainHit::HistoryBtn, &st, false), Some("历史与收藏"));
        assert_eq!(main_hit_tooltip(MainHit::SettingsBtn, &st, false), Some("设置"));
        assert_eq!(main_hit_tooltip(MainHit::CloudKeyEyeBtn, &st, false), Some("显示 API 密钥"));
        assert_eq!(main_hit_tooltip(MainHit::CloudKeyEyeBtn, &st, true), Some("隐藏 API 密钥"));

        let mut map = HashMap::new();
        assert_eq!(toggle_eased(&map, MainHit::TogglePopup, true), 1.0);
        assert_eq!(toggle_eased(&map, MainHit::TogglePopup, false), 0.0);
        map.insert(MainHit::TogglePopup, 0.5);
        assert!((toggle_eased(&map, MainHit::TogglePopup, false) - 0.5).abs() < 1e-5);
    }

    #[test]
    fn data_ocr_engine_layout_avoids_overlap_at_680px_and_stays_inline_when_wide() {
        // At 680px min window width: rail=204, side margins=56 -> cw=420px
        let narrow_left = 232.0;
        let narrow_right = narrow_left + 420.0;
        let narrow = compute_data_ocr_engine_layout(narrow_left, narrow_right, 378.0, 1.0);
        assert!(narrow.stacked, "680px narrow layout must stack label above OCR engine pills");
        for (_, _, _, br) in narrow.buttons {
            assert!(
                br.top >= narrow.label_rect.bottom,
                "label {:?} must not overlap button {:?}",
                narrow.label_rect,
                br
            );
            assert!(
                br.left >= narrow_left + 17.5 && br.right <= narrow_right - 17.5,
                "button {:?} overflowed narrow card [{narrow_left}, {narrow_right}]",
                br
            );
        }

        // At 920px default window width: cw=660px -> inline single row with zero overlap
        let wide_left = 232.0;
        let wide_right = wide_left + 660.0;
        let wide = compute_data_ocr_engine_layout(wide_left, wide_right, 378.0, 1.0);
        assert!(!wide.stacked, "wide layout should keep label and OCR engine pills inline");
        assert!(
            wide.label_rect.right < wide.buttons[0].3.left,
            "inline label {:?} overlaps first button {:?}",
            wide.label_rect,
            wide.buttons[0].3
        );
    }

    #[test]
    fn interaction_settings_scroll_bounds_and_toggle_targets_cover_quick_bar_and_triggers() {
        let mut st = MainViewState {
            palette: Palette::for_dark(false),
            target_code: "zh".into(),
            recent_target_languages: Vec::new(),
            model_state: "idle".into(),
            model_pill_label: String::new(),
            model_detail_name: String::new(),
            model_detail_device: String::new(),
            result_badge: String::new(),
            status_text: String::new(),
            status_is_error: false,
            status_is_success: false,
            translating: false,
            has_result: false,
            has_segments: false,
            is_polish_result: false,
            polish_diff_enabled: true,
            result_can_preview: false,
            result_preview_active: false,
            result_has_formula_or_table: false,
            source_preview_active: false,
            source_has_formula_or_table: false,
            webview2_version: None,
            is_favourite: false,
            copied_feedback: false,
            source_chars: 0,
            glossary_hits: 0,
            vocab_due_count: 0,
            tm_entry_count: 0,
            settings_open: true,
            section: SettingsSection::Interaction,
            profiles: Vec::new(),
            active_profile: String::new(),
            model_settings: ModelSettings::default(),
            inference_device: "auto".into(),
            cloud_feedback: String::new(),
            cloud_feedback_error: false,
            cloud_testing: false,
            cloud_fetching_models: false,
            checking_update: false,
            available_update: None,
            display: DisplaySettings::default(),
            interaction: InteractionSettings::default(),
            preferences: Preferences::default(),
            glossary: Glossary::default(),
            startup_enabled: false,
        };

        let bottom = settings_content_bottom_logical(&st, 920.0);
        // Bottom footer note ends at 1224 logical px; content bottom must provide clean bottom margin.
        assert!(
            bottom >= 1240.0,
            "Interaction content bottom ({bottom}) must comfortably clear bottom card + footer"
        );
        // At default 540px and compact 360px heights, max scroll must remain positive so nothing clips off-bottom.
        assert!((bottom - 540.0) > 650.0);
        assert!((bottom - 360.0) > 850.0);

        // Toggle targets must track both Quick Bar toggles cleanly.
        st.preferences.quick_bar_enabled = false;
        st.preferences.quick_bar_auto_hide = true;
        let targets = toggle_targets(&st);
        assert!(targets.contains(&(MainHit::ToggleQuickBar, false)));
        assert!(targets.contains(&(MainHit::ToggleQuickBarAutoHide, true)));

        // Selector label helpers resolve all configured options cleanly.
        assert_eq!(choice_label(TRAY_LEFT_CLICK_CHOICES, "pin_screenshot", ""), "截屏贴图");
        assert_eq!(choice_label(TRAY_MIDDLE_CLICK_CHOICES, "none", ""), "无操作");
        assert_eq!(choice_label(DOUBLE_TAP_MOD_CHOICES, "alt", ""), "Alt × 2");
        assert_eq!(choice_label(DOUBLE_TAP_ACTION_CHOICES, "ocr_formula", ""), "公式识别");
        assert_eq!(choice_label(MOUSE_XBUTTON_CHOICES, "spotlight", ""), "聚光灯");
    }

    #[test]
    fn main_window_capturechanged_htmaxbutton_and_profile_key_reset_live_win32() {
        use windows::Win32::Graphics::Gdi::{ClientToScreen, UpdateWindow};
        use windows::Win32::UI::WindowsAndMessaging::{
            DestroyWindow, DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
        };

        let pump = || unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        };

        let st = MainViewState {
            palette: Palette::for_dark(true),
            target_code: "zh".into(),
            recent_target_languages: Vec::new(),
            model_state: "idle".into(),
            model_pill_label: "本地".into(),
            model_detail_name: "Hy-MT2".into(),
            model_detail_device: "CPU".into(),
            result_badge: String::new(),
            status_text: String::new(),
            status_is_error: false,
            status_is_success: false,
            translating: false,
            has_result: false,
            has_segments: false,
            is_polish_result: false,
            polish_diff_enabled: true,
            result_can_preview: false,
            result_preview_active: false,
            result_has_formula_or_table: false,
            source_preview_active: false,
            source_has_formula_or_table: false,
            webview2_version: None,
            is_favourite: false,
            copied_feedback: false,
            source_chars: 0,
            glossary_hits: 0,
            vocab_due_count: 0,
            tm_entry_count: 0,
            settings_open: true,
            section: SettingsSection::Model,
            profiles: vec!["Profile A".into(), "Profile B".into()],
            active_profile: "Profile A".into(),
            model_settings: ModelSettings::default(),
            inference_device: "auto".into(),
            cloud_feedback: String::new(),
            cloud_feedback_error: false,
            cloud_testing: false,
            cloud_fetching_models: false,
            checking_update: false,
            available_update: None,
            display: DisplaySettings::default(),
            interaction: InteractionSettings::default(),
            preferences: Preferences::default(),
            glossary: Glossary::default(),
            startup_enabled: false,
        };

        let activated = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let activated_cb = std::rc::Rc::clone(&activated);
        let win = MainWindow::create(st, move |act| {
            if matches!(act, MainAction::WindowActivated) {
                activated_cb.set(activated_cb.get() + 1);
            }
        })
        .expect("create main win");
        let hwnd = win.hwnd();

        // 0. WM_ACTIVATE emits WindowActivated on activation and never on WA_INACTIVE
        unsafe {
            SendMessageW(hwnd, WM_ACTIVATE, WPARAM(WA_INACTIVE as usize), LPARAM(0));
        }
        assert_eq!(activated.get(), 0, "WA_INACTIVE must not emit WindowActivated");
        unsafe {
            SendMessageW(hwnd, WM_ACTIVATE, WPARAM(1), LPARAM(0));
        }
        let after_active = activated.get();
        assert!(after_active >= 1, "WA_ACTIVE must emit WindowActivated");
        unsafe {
            SendMessageW(hwnd, WM_ACTIVATE, WPARAM(WA_INACTIVE as usize), LPARAM(0));
        }
        assert_eq!(
            activated.get(),
            after_active,
            "subsequent WA_INACTIVE must not emit WindowActivated"
        );

        // 1. WM_CAPTURECHANGED clears scroll_drag and pressed
        MAIN_INST.with(|c| {
            let mut b = c.borrow_mut();
            let m = b.as_mut().unwrap();
            m.scroll_drag = Some((
                MainHit::SettingsScroll,
                D2D_RECT_F {
                    left: 900.0,
                    top: 80.0,
                    right: 912.0,
                    bottom: 500.0,
                },
            ));
            m.pressed = Some(MainHit::SettingsScroll);
        });
        unsafe {
            SendMessageW(hwnd, WM_CAPTURECHANGED, WPARAM(0), LPARAM(0));
        }
        MAIN_INST.with(|c| {
            let b = c.borrow();
            let m = b.as_ref().unwrap();
            assert!(m.scroll_drag.is_none(), "WM_CAPTURECHANGED must clear scroll_drag");
            assert!(m.pressed.is_none(), "WM_CAPTURECHANGED must clear pressed");
        });

        // 2. Switching active_profile resets cloud_key_visible to false
        MAIN_INST.with(|c| {
            let mut b = c.borrow_mut();
            let m = b.as_mut().unwrap();
            m.cloud_key_visible = true;
            unsafe {
                SendMessageW(m.cloud_key_edit, EM_SETPASSWORDCHAR, WPARAM(0), LPARAM(0));
            }
        });
        win.with_state(|s| {
            s.active_profile = "Profile B".into();
        });
        MAIN_INST.with(|c| {
            let b = c.borrow();
            let m = b.as_ref().unwrap();
            assert!(
                !m.cloud_key_visible,
                "switching active_profile must reset cloud_key_visible to false"
            );
        });

        // 3. WM_NCHITTEST over WinMaxBtn returns HTMAXBUTTON (Win11 Snap Layouts)
        unsafe {
            let _ = UpdateWindow(hwnd);
        }
        pump();
        // Force a paint into client DC so `m.hits` contains caption button HitBoxes even if window is hidden
        MAIN_INST.with(|c| {
            let mut b = c.borrow_mut();
            let m = b.as_mut().unwrap();
            if !m.hits.iter().any(|h| h.id == MainHit::WinMaxBtn) {
                let sc = m.dpi as f32 / 96.0;
                let mut rc = RECT::default();
                unsafe {
                    let _ = GetClientRect(hwnd, &mut rc);
                }
                let w = (rc.right - rc.left) as f32;
                let bw = 34.0 * sc;
                let bh = 28.0 * sc;
                let gap = 2.0 * sc;
                let close_left = w - 10.0 * sc - bw;
                let max_r = D2D_RECT_F {
                    left: close_left - gap - bw,
                    top: 12.0 * sc,
                    right: close_left - gap,
                    bottom: 12.0 * sc + bh,
                };
                m.hits.push(HitBox {
                    id: MainHit::WinMaxBtn,
                    rect: max_r,
                    enabled: true,
                });
            }
        });
        let mut max_pt = MAIN_INST.with(|c| {
            let b = c.borrow();
            let m = b.as_ref().unwrap();
            let hb = m.hits.iter().find(|h| h.id == MainHit::WinMaxBtn).unwrap();
            POINT {
                x: ((hb.rect.left + hb.rect.right) * 0.5) as i32,
                y: ((hb.rect.top + hb.rect.bottom) * 0.5) as i32,
            }
        });
        unsafe {
            let _ = ClientToScreen(hwnd, &mut max_pt);
            let lp = LPARAM(((max_pt.y as isize) << 16) | (max_pt.x as isize & 0xFFFF));
            let ht = SendMessageW(hwnd, WM_NCHITTEST, WPARAM(0), lp).0;
            assert_eq!(
                ht, HTMAXBUTTON as isize,
                "WM_NCHITTEST over custom maximize button must return HTMAXBUTTON"
            );
        }

        MAIN_INST.with(|c| {
            if let Some(mut m) = c.borrow_mut().take() {
                m.surface.discard();
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(m.edit_brush.0));
                    let _ = DeleteObject(HGDIOBJ(m.edit_font.0));
                }
            }
        });
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        pump();
    }
}

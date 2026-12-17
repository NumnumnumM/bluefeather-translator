//! State structs, dual inline preview orchestration, layout/paint plumbing,
//! animation ticking, and hit/scroll helpers for `MainWindow`.

use crate::core::config::{
    DisplaySettings, InteractionSettings, ModelSettings, Preferences,
};
use crate::core::glossary::Glossary;
use crate::platform::theme::{rgb_to_colorref, scale_px};
use crate::ui::d2d::{BtnStyle, Canvas, D2dSurface, HitBox, IconKind};
use crate::ui::palette::Palette;
use crate::ui::preview_pane::{InlinePreviewPane, PreviewPushStatus, PREVIEW_STREAM_THROTTLE_MS};
use crate::ui::richedit::{RichEditBox, StreamRevealer};
use crate::ui::webview_preview::detect_webview2_version;
use crate::ui::win32_util::{drag_richedit_scroll, drag_scroll_px};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{
    CreateFontW, InvalidateRect, RedrawWindow, FW_NORMAL, HBRUSH, HDC, HFONT, RDW_ALLCHILDREN,
    RDW_ERASE, RDW_INVALIDATE, RDW_UPDATENOW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BeginDeferWindowPos, DeferWindowPos, EndDeferWindowPos, GetClientRect, GetWindowTextLengthW,
    GetWindowTextW, IsWindowVisible, IsZoomed, KillTimer, SendMessageW, SetTimer, SetWindowPos,
    SetWindowTextW, ShowWindow, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOCOPYBITS, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, WM_APP,
};

use super::paint_main::paint_translation_view;
use super::paint_settings::{paint_settings_view, settings_content_bottom_logical};
use super::wndproc::handle_inline_preview_event;

pub const WM_APP_EVENT: u32 = WM_APP + 1;

pub(super) const ID_CLOUD_URL: u16 = 301;
pub(super) const ID_CLOUD_MODEL: u16 = 302;
pub(super) const ID_CLOUD_KEY: u16 = 303;
pub(super) const EN_SETFOCUS: u16 = 0x0100;
pub(super) const EN_KILLFOCUS: u16 = 0x0200;
pub(super) const EN_CHANGE: u16 = 0x0300;
pub(super) const EM_SETPASSWORDCHAR: u32 = 0x00CC;
pub(super) const TIMER_MAIN_TOOLTIP: usize = 2001;
pub(super) const TIMER_MAIN_ANIM: usize = 2002;
pub(super) const TIMER_PREVIEW_FLUSH: usize = 2003;
pub(super) const TOOLTIP_DELAY_MS: u32 = 400;
pub(super) const ANIM_TICK_MS: u32 = 16;
pub(super) const HOVER_FADE_SECS: f32 = 0.12;
pub(super) const TOGGLE_SLIDE_SECS: f32 = 0.16;

pub(super) const FONT_CHOICES: &[(&str, &str)] = &[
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

pub(super) const TRAY_LEFT_CLICK_CHOICES: &[(&str, &str)] = &[
    ("open", "打开主窗口"),
    ("screenshot", "截屏翻译"),
    ("ocr_formula", "公式识别"),
    ("pin_screenshot", "截屏贴图"),
    ("spotlight", "聚光灯"),
    ("ocr_only", "截屏识字"),
];

pub(super) const TRAY_MIDDLE_CLICK_CHOICES: &[(&str, &str)] = &[
    ("screenshot", "截屏翻译"),
    ("ocr_formula", "公式识别"),
    ("pin_screenshot", "截屏贴图"),
    ("spotlight", "聚光灯"),
    ("open", "打开主窗口"),
    ("ocr_only", "截屏识字"),
    ("none", "无操作"),
];

pub(super) const DOUBLE_TAP_MOD_CHOICES: &[(&str, &str)] = &[
    ("none", "关闭"),
    ("alt", "Alt × 2"),
    ("ctrl", "Ctrl × 2"),
    ("shift", "Shift × 2"),
];

pub(super) const DOUBLE_TAP_ACTION_CHOICES: &[(&str, &str)] = &[
    ("screenshot", "截屏翻译"),
    ("ocr_formula", "公式识别"),
    ("pin_screenshot", "截屏贴图"),
    ("spotlight", "聚光灯"),
];

pub(super) const MOUSE_XBUTTON_CHOICES: &[(&str, &str)] = &[
    ("none", "无操作"),
    ("screenshot", "截屏翻译"),
    ("ocr_formula", "公式识别"),
    ("pin_screenshot", "截屏贴图"),
    ("spotlight", "聚光灯"),
];

pub(super) const INTERACTION_CONTENT_BOTTOM_LOGICAL: f32 = 1384.0;

pub(super) fn choice_label<'a>(choices: &[(&str, &'a str)], code: &str, fallback: &'a str) -> &'a str {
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
        suppress_thinking: bool,
    },
    TestCloud {
        base_url: String,
        model: String,
        api_key: String,
        suppress_thinking: bool,
    },
    ToggleSuppressThinking,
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
    SetSpeechEngine(String),
    SetSpeechZhVoice(String),
    SetSpeechEnVoice(String),
    EditSpeechCloud,
    TestSpeech,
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
    ToggleUiaClipboardFallback,
    ToggleDragOcrBadge,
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
pub(super) enum MainHit {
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
    ToggleSuppressThinking,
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
    ToggleUiaClipboardFallback,
    ToggleDragOcrBadge,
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
    SpeechEngineEdge,
    SpeechEngineCloud,
    SpeechEngineLocal,
    SpeechZhVoicePicker,
    SpeechEnVoicePicker,
    EditSpeechCloudBtn,
    SpeechRate(usize),
    TestSpeechBtn,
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
    pub speaking_source: bool,
    pub speaking_translation: bool,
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

pub(super) struct MainInner {
    pub(super) hwnd: HWND,
    pub(super) dpi: u32,
    pub(super) surface: D2dSurface,
    pub(super) source_box: RichEditBox,
    pub(super) result_box: RichEditBox,
    pub(super) result_revealer: StreamRevealer,
    // Inline lazy WebView2 preview panes (zero overhead until toggled or auto-previewed)
    pub(super) result_preview: InlinePreviewPane,
    pub(super) result_raw_text: String,
    pub(super) result_last_streaming: bool,
    pub(super) result_flush_pending: bool,
    pub(super) source_preview: InlinePreviewPane,
    // Native single-line Edit controls shown only inside Settings -> Model -> Cloud
    pub(super) cloud_url_edit: HWND,
    pub(super) cloud_model_edit: HWND,
    pub(super) cloud_key_edit: HWND,
    pub(super) edit_font: HFONT,
    pub(super) edit_brush: HBRUSH,
    pub(super) cloud_edits_synced: bool,
    pub(super) cloud_key_visible: bool,
    pub(super) focused_cloud_edit: Option<usize>,
    pub(super) state: MainViewState,
    pub(super) hits: Vec<HitBox<MainHit>>,
    pub(super) hover: Option<MainHit>,
    pub(super) pressed: Option<MainHit>,
    pub(super) hover_t: HashMap<MainHit, f32>,
    pub(super) toggle_t: HashMap<MainHit, f32>,
    pub(super) anim_running: bool,
    pub(super) last_anim_tick: Option<Instant>,
    pub(super) tooltip_ready: bool,
    pub(super) scroll_drag: Option<(MainHit, D2D_RECT_F)>,
    pub(super) src_scroll_track: Option<D2D_RECT_F>,
    pub(super) res_scroll_track: Option<D2D_RECT_F>,
    pub(super) settings_scroll_y: f32,
    pub(super) settings_max_scroll: f32,
    pub(super) settings_scroll_track: Option<D2D_RECT_F>,
    pub(super) on_action: Option<Box<dyn Fn(MainAction)>>,
}

thread_local! {
    pub(super) static MAIN_INST: RefCell<Option<MainInner>> = const { RefCell::new(None) };
}

/// Shared D2D paint context bundling immutable frame state and reusable hit-box sink.
pub(super) struct UiPaintCtx<'a, 'c> {
    pub(super) c: &'a mut Canvas<'c>,
    pub(super) sc: f32,
    pub(super) dpi: u32,
    pub(super) hover: Option<MainHit>,
    pub(super) pressed: Option<MainHit>,
    pub(super) hover_t: &'a HashMap<MainHit, f32>,
    pub(super) toggle_t: &'a HashMap<MainHit, f32>,
    pub(super) pal: Palette,
    pub(super) hits: &'a mut Vec<HitBox<MainHit>>,
}

impl<'a, 'c> UiPaintCtx<'a, 'c> {
    #[inline]
    pub(super) fn ht(&self, id: MainHit) -> f32 {
        hover_fade(self.hover_t, self.hover, id)
    }

    #[inline]
    pub(super) fn tt(&self, id: MainHit, on: bool) -> f32 {
        toggle_eased(self.toggle_t, id, on)
    }

    #[inline]
    pub(super) fn hairline(&self) -> (u32, f32) {
        if self.pal.dark {
            (0xFFFFFF, 0.065)
        } else {
            (0x000000, 0.06)
        }
    }

    #[inline]
    pub(super) fn sep(&self, x1: f32, y: f32, x2: f32) {
        let (rgb, alpha) = self.hairline();
        self.c.draw_line(x1, y, x2, y, rgb, alpha, 1.0);
    }

    #[inline]
    pub(super) fn btn(
        &mut self,
        rect: D2D_RECT_F,
        label: &str,
        icon: Option<IconKind>,
        style: BtnStyle,
        id: MainHit,
        enabled: bool,
    ) {
        self.c.draw_pill_button_fade(
            rect,
            label,
            icon,
            style,
            self.ht(id),
            self.pressed == Some(id),
            !enabled,
            self.dpi,
            &self.pal,
        );
        self.hits.push(HitBox { id, rect, enabled });
    }
}

/// Shared dual-card workspace geometry in physical pixels (keeps `layout()`, preview bounds,
/// and D2D scrollbar painting 100% aligned).
pub(super) struct CardWorkspacePx {
    pub(super) pad_x: i32,
    pub(super) gap: i32,
    pub(super) card_top: i32,
    pub(super) card_bot: i32,
    pub(super) card_w: i32,
    pub(super) card_head: i32,
    pub(super) card_foot: i32,
}

impl MainInner {
    pub(super) fn px(&self, logical: i32) -> i32 {
        scale_px(logical, self.dpi)
    }

    pub(super) fn card_workspace_px(&self, w: i32, h: i32) -> CardWorkspacePx {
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
        CardWorkspacePx {
            pad_x,
            gap,
            card_top,
            card_bot,
            card_w,
            card_head: self.px(42),
            card_foot: self.px(34),
        }
    }

    pub(super) fn sync_editors(&mut self) {
        let pal = self.state.palette;
        self.source_box
            .update_appearance(pal.card, pal.ink, "", 12, 4);
        self.result_box
            .set_semantic_colors(pal.accent_text, pal.muted, pal.code_accent());
        self.result_box.update_appearance(
            pal.card_result,
            pal.ink,
            &self.state.display.font_family,
            self.state.display.font_size,
            self.state.display.spacing,
        );
        self.result_preview
            .sync_theme(pal, &self.state.display, pal.card_result);
        self.source_preview
            .sync_theme(pal, &self.state.display, pal.card);
    }

    pub(super) fn window_is_visible(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd).as_bool() }
    }

    pub(super) fn result_showing_webview(&self) -> bool {
        self.window_is_visible()
            && !self.state.settings_open
            && self.result_preview.is_ready_to_display()
    }

    pub(super) fn source_showing_webview(&self) -> bool {
        self.window_is_visible()
            && !self.state.settings_open
            && self.source_preview.is_ready_to_display()
    }

    pub(super) fn clear_preview_flush_timer(&mut self) {
        if self.result_flush_pending {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_PREVIEW_FLUSH);
            }
            self.result_flush_pending = false;
        }
    }

    pub(super) fn compute_card_preview_rects(&self, w: i32, h: i32) -> (RECT, RECT) {
        let g = self.card_workspace_px(w, h);
        let inset_x = self.px(2).max(1);
        let inset_y = self.px(1).max(1);
        let top = g.card_top + g.card_head + inset_y;
        let bottom = (g.card_bot - g.card_foot - inset_y).max(top + self.px(28));
        let src_rect = RECT {
            left: g.pad_x + inset_x,
            top,
            right: (g.pad_x + g.card_w - inset_x).max(g.pad_x + inset_x + self.px(80)),
            bottom,
        };
        let res_left = g.pad_x + g.card_w + g.gap + inset_x;
        let res_rect = RECT {
            left: res_left,
            top,
            right: (w - g.pad_x - inset_x).max(res_left + self.px(80)),
            bottom,
        };
        (src_rect, res_rect)
    }

    pub(super) fn current_preview_rects(&self) -> (RECT, RECT) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        self.compute_card_preview_rects((rc.right - rc.left).max(1), (rc.bottom - rc.top).max(1))
    }

    pub(super) fn ensure_preview_host(&mut self, is_source: bool) -> Result<(), String> {
        let pane = if is_source {
            &self.source_preview
        } else {
            &self.result_preview
        };
        if let Some(reason) = pane.failure_reason() {
            return Err(reason.to_string());
        }
        if pane.has_host() {
            return Ok(());
        }
        let (src_rect, res_rect) = self.current_preview_rects();
        let pal = self.state.palette;
        let (bounds, bg_rgb) = if is_source {
            (src_rect, pal.card)
        } else {
            (res_rect, pal.card_result)
        };
        let pane = if is_source {
            &mut self.source_preview
        } else {
            &mut self.result_preview
        };
        pane.ensure_host(
            self.hwnd,
            bounds,
            bg_rgb,
            pal,
            &self.state.display,
            move |ev| handle_inline_preview_event(is_source, ev),
        )
    }

    pub(super) fn push_result_preview(&mut self, streaming: bool) {
        if !streaming {
            self.clear_preview_flush_timer();
        }
        match self
            .result_preview
            .push_content(&self.result_raw_text, streaming, false)
        {
            PreviewPushStatus::Sent => self.clear_preview_flush_timer(),
            PreviewPushStatus::Throttled => {
                if !self.result_flush_pending {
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
            PreviewPushStatus::Unchanged | PreviewPushStatus::Skipped => {}
        }
    }

    pub(super) fn set_result_preview_active_inner(&mut self, active: bool) -> Result<(), String> {
        if !active {
            let was_active = self.state.result_preview_active;
            self.state.result_preview_active = false;
            self.clear_preview_flush_timer();
            self.result_preview.deactivate(false, true);
            if was_active {
                self.layout();
                self.repaint();
            }
            return Ok(());
        }
        if !self.state.result_can_preview || self.result_raw_text.is_empty() {
            self.state.result_preview_active = false;
            self.result_preview.set_active(false);
            self.layout();
            self.repaint();
            return Ok(());
        }
        // If hidden in tray or inside Settings, defer WebView2 creation/resume until shown.
        if !self.window_is_visible() || self.state.settings_open {
            if let Some(reason) = self.result_preview.failure_reason() {
                return Err(reason.to_string());
            }
            if self.state.webview2_version.is_none() && detect_webview2_version().is_none() {
                return Err(
                    "未检测到 Edge WebView2 运行时，已保持原生轻量渲染（可在设置→显示中下载）。"
                        .to_string(),
                );
            }
            self.state.result_preview_active = true;
            self.result_preview.set_active(true);
            return Ok(());
        }
        let was_active = self.state.result_preview_active && self.result_preview.has_host();
        self.ensure_preview_host(false)?;
        self.state.result_preview_active = true;
        self.result_preview.set_active(true);
        if !was_active {
            self.result_preview.resume();
        }
        self.push_result_preview(self.result_last_streaming);
        if !was_active {
            self.layout();
            self.repaint();
        }
        Ok(())
    }

    pub(super) fn set_source_preview_active_inner(&mut self, active: bool) -> Result<(), String> {
        if !active {
            let was_active = self.state.source_preview_active;
            self.state.source_preview_active = false;
            self.source_preview.deactivate(false, true);
            if was_active {
                self.layout();
                self.repaint();
            }
            return Ok(());
        }
        let raw = self.source_box.get_text();
        if raw.trim().is_empty() {
            self.state.source_preview_active = false;
            self.source_preview.set_active(false);
            self.layout();
            self.repaint();
            return Ok(());
        }
        self.ensure_preview_host(true)?;
        self.state.source_preview_active = true;
        self.source_preview.set_active(true);
        self.source_preview.resume();
        let _ = self.source_preview.push_content(&raw, false, false);
        self.layout();
        self.repaint();
        Ok(())
    }

    pub(super) fn suspend_all_previews(&mut self) {
        self.clear_preview_flush_timer();
        self.result_preview.suspend();
        self.source_preview.suspend();
    }

    pub(super) fn resume_active_previews(&mut self) {
        if !self.window_is_visible() || self.state.settings_open {
            return;
        }
        if self.state.result_preview_active && !self.result_raw_text.is_empty() {
            if !self.result_preview.has_host() && self.ensure_preview_host(false).is_err() {
                self.state.result_preview_active = false;
                self.result_preview.set_active(false);
            } else {
                self.result_preview.set_active(true);
                self.result_preview.resume();
                self.push_result_preview(self.result_last_streaming);
            }
        }
        if self.state.source_preview_active {
            let raw = self.source_box.get_text();
            if raw.trim().is_empty()
                || (!self.source_preview.has_host() && self.ensure_preview_host(true).is_err())
            {
                self.state.source_preview_active = false;
                self.source_preview.set_active(false);
            } else {
                self.source_preview.set_active(true);
                self.source_preview.resume();
                let _ = self.source_preview.push_content(&raw, false, false);
            }
        }
    }

    pub(super) fn notify_preview_window_moved(&self) {
        self.result_preview.notify_parent_moved();
        self.source_preview.notify_parent_moved();
    }

    pub(super) fn reset_cloud_key_visibility(&mut self) {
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

    pub(super) fn sync_cloud_edits(&mut self) {
        let c = &self.state.model_settings.cloud;
        set_edit_text(self.cloud_url_edit, &c.base_url);
        set_edit_text(self.cloud_model_edit, &c.model);
        set_edit_text(self.cloud_key_edit, &c.api_key);
        self.cloud_edits_synced = true;
    }

    pub(super) fn repaint(&self) {
        unsafe {
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }

    pub(super) fn clear_tooltip(&mut self) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_MAIN_TOOLTIP);
        }
        self.tooltip_ready = false;
    }

    pub(super) fn open_settings_view(&mut self, section: Option<SettingsSection>) {
        self.clear_tooltip();
        self.hover = None;
        self.hover_t.clear();
        self.seed_toggle_targets();
        self.state.settings_open = true;
        if let Some(sec) = section {
            self.state.section = sec;
        }
        self.settings_scroll_y = 0.0;
        self.layout();
    }

    pub(super) fn close_settings_view(&mut self) {
        self.clear_tooltip();
        self.hover = None;
        self.hover_t.clear();
        self.reset_cloud_key_visibility();
        self.state.settings_open = false;
        self.resume_active_previews();
        self.settings_scroll_y = 0.0;
        self.layout();
    }

    pub(super) fn seed_toggle_targets(&mut self) {
        self.toggle_t.clear();
        for (id, on) in toggle_targets(&self.state) {
            self.toggle_t.insert(id, if on { 1.0 } else { 0.0 });
        }
    }

    pub(super) fn ensure_anim_running(&mut self) {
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

    pub(super) fn stop_anim(&mut self) {
        if self.anim_running {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_MAIN_ANIM);
            }
            self.anim_running = false;
        }
        self.last_anim_tick = None;
    }

    pub(super) fn step_animations(&mut self) {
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
        let hover_now = self.hover;
        self.hover_t.retain(|&id, val| {
            let target = if hover_now == Some(id) { 1.0 } else { 0.0 };
            if (*val - target).abs() <= hover_step {
                if (*val - target).abs() > f32::EPSILON {
                    need_chrome_repaint = true;
                }
                *val = target;
                target != 0.0
            } else if *val < target {
                *val = (*val + hover_step).min(1.0);
                any_moving = true;
                need_chrome_repaint = true;
                true
            } else {
                *val = (*val - hover_step).max(0.0);
                any_moving = true;
                need_chrome_repaint = true;
                true
            }
        });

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

        let mut fade_ticked = false;
        if self.result_revealer.has_pending() {
            if let Some(slice) = self.result_revealer.advance(dt) {
                if self
                    .result_box
                    .set_rich_text_animated_and_tick_fade(&slice, 0.0, true)
                {
                    any_moving = true;
                }
                fade_ticked = true;
                need_chrome_repaint = true;
            }
            if self.result_revealer.has_pending() {
                any_moving = true;
            }
        }
        if !fade_ticked && self.result_box.tick_fade() {
            any_moving = true;
        }

        if !any_moving {
            self.stop_anim();
        }
        if need_chrome_repaint {
            self.repaint();
        }
    }

    pub(super) fn arm_tooltip_for_hover(&mut self) {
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

    pub(super) fn clamp_settings_scroll(&mut self, w_px: i32, h_px: i32) {
        let sc = (self.dpi as f32 / 96.0).max(0.5);
        let content_bottom = settings_content_bottom_logical(&self.state, (w_px as f32) / sc);
        self.settings_max_scroll = (content_bottom - (h_px as f32) / sc).max(0.0);
        self.settings_scroll_y = self.settings_scroll_y.clamp(0.0, self.settings_max_scroll);
    }

    /// Apply a scrollbar drag update using shared `win32_util` helpers.
    /// Returns `true` when Settings scrolled and child EDIT controls need immediate redraw.
    pub(super) fn apply_scroll_drag(&mut self, kind: MainHit, track: D2D_RECT_F, y: f32) -> bool {
        match kind {
            MainHit::SourceScroll => {
                let _ = drag_richedit_scroll(Some(track), y, &self.source_box);
                false
            }
            MainHit::ResultScroll => {
                let _ = drag_richedit_scroll(Some(track), y, &self.result_box);
                false
            }
            MainHit::SettingsScroll
                if drag_scroll_px(
                    Some(track),
                    y,
                    self.settings_max_scroll,
                    &mut self.settings_scroll_y,
                ) =>
            {
                self.layout();
                true
            }
            _ => false,
        }
    }

    pub(super) fn layout(&mut self) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);

        if !self.state.settings_open {
            self.focused_cloud_edit = None;
            for h_ed in [self.cloud_url_edit, self.cloud_model_edit, self.cloud_key_edit] {
                unsafe {
                    let _ = ShowWindow(h_ed, SW_HIDE);
                }
            }
            let g = self.card_workspace_px(w, h);
            let inner_pad_x = self.px(18);
            let inner_pad_top = self.px(12);
            let inner_pad_bot = self.px(8);

            let left_x = g.pad_x + inner_pad_x;
            let right_x = g.pad_x + g.card_w + g.gap + inner_pad_x;
            let ed_top = g.card_top + g.card_head + inner_pad_top;
            let ed_h = (g.card_bot - g.card_foot - inner_pad_bot - ed_top).max(self.px(28));
            let ed_w = (g.card_w - inner_pad_x * 2).max(self.px(80));

            let (src_wv_rect, res_wv_rect) = self.compute_card_preview_rects(w, h);
            let show_src_wv = self.source_showing_webview();
            let show_res_wv = self.result_showing_webview();

            self.source_box.set_bounds(left_x, ed_top, ed_w, ed_h);
            self.result_box.set_bounds(right_x, ed_top, ed_w, ed_h);
            self.source_box.set_visible(!show_src_wv);
            self.result_box.set_visible(!show_res_wv);
            self.source_preview
                .set_bounds_and_visible(src_wv_rect, show_src_wv);
            self.result_preview
                .set_bounds_and_visible(res_wv_rect, show_res_wv);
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
                let content_w = (w - content_x - self.px(28))
                    .min(self.px(740))
                    .max(self.px(320));
                let field_x = content_x + self.px(128);
                let field_w = (content_x + content_w - self.px(28) - field_x).max(self.px(100));
                let field_h = self.px(20);
                let clip_top = self.px(82);
                let clip_bot = h - self.px(6);
                let edits = [self.cloud_url_edit, self.cloud_model_edit, self.cloud_key_edit];
                unsafe {
                    // Atomically reposition all 3 sibling EDITs with SWP_NOCOPYBITS so moving one
                    // over a sibling's previous rect can never BitBlt-smear stale text onto it.
                    let mut hdwp = BeginDeferWindowPos(edits.len() as i32).ok();
                    let mut visible_edits = [HWND::default(); 3];
                    let mut vis_count = 0usize;
                    for (i, ed) in edits.into_iter().enumerate() {
                        let shell_top = ((322.0 + (i as f32) * 44.0 - self.settings_scroll_y) * sc)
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
                            visible_edits[vis_count] = ed;
                            vis_count += 1;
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
                    for &ed in &visible_edits[..vis_count] {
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

    pub(super) fn paint(&mut self, hdc: HDC) {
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
        if self.state.settings_open {
            self.clamp_settings_scroll(rc.right - rc.left, rc.bottom - rc.top);
        }
        let set_scroll_y = self.settings_scroll_y;
        let set_max_scroll = self.settings_max_scroll;
        let mut next_src_tr: Option<D2D_RECT_F> = None;
        let mut next_res_tr: Option<D2D_RECT_F> = None;
        let mut next_set_tr: Option<D2D_RECT_F> = None;

        let hover_t = &self.hover_t;
        let toggle_t = &self.toggle_t;
        let st = &self.state;
        let pal = st.palette;
        let hits = &mut self.hits;
        hits.clear();

        self.surface.paint_hdc(hdc, |c: &mut Canvas<'_>| {
            c.clear(pal.canvas);
            let mut ctx = UiPaintCtx {
                c,
                sc,
                dpi,
                hover,
                pressed,
                hover_t,
                toggle_t,
                pal,
                hits,
            };
            if !st.settings_open {
                paint_translation_view(&mut ctx, w, h, st, is_maximized);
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
                for (scroll_opt, hit_id, right_edge, out_slot) in [
                    (src_scroll, MainHit::SourceScroll, pad_x + card_w, &mut next_src_tr),
                    (res_scroll, MainHit::ResultScroll, w - pad_x, &mut next_res_tr),
                ] {
                    if let Some(ss) = scroll_opt {
                        let tr = D2D_RECT_F {
                            left: right_edge - 12.0 * sc,
                            top: ed_top,
                            right: right_edge - 2.0 * sc,
                            bottom: ed_bot,
                        };
                        ctx.c.draw_fluent_scrollbar(
                            tr,
                            ss.ratio_top,
                            ss.ratio_size,
                            hover == Some(hit_id),
                            pressed == Some(hit_id),
                            sc,
                            &pal,
                        );
                        *out_slot = Some(tr);
                        ctx.hits.push(HitBox {
                            id: hit_id,
                            rect: tr,
                            enabled: true,
                        });
                    }
                }
            } else {
                paint_settings_view(
                    &mut ctx,
                    w,
                    h,
                    st,
                    is_maximized,
                    set_scroll_y,
                    focused_cloud_edit,
                    cloud_key_visible,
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
                    ctx.c.draw_fluent_scrollbar(
                        tr,
                        ratio_top,
                        ratio_size,
                        hover == Some(MainHit::SettingsScroll),
                        pressed == Some(MainHit::SettingsScroll),
                        sc,
                        &pal,
                    );
                    next_set_tr = Some(tr);
                    ctx.hits.push(HitBox {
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
                        if let Some(hb) = ctx.hits.iter().find(|hb| hb.id == hov && hb.enabled) {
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
                                120.0 * sc
                            } else {
                                h
                            };
                            let tip_bounds = D2D_RECT_F {
                                left: 0.0,
                                top: 0.0,
                                right: w,
                                bottom: max_bottom,
                            };
                            ctx.c.draw_tooltip_pill(hb.rect, tip_bounds, tip, sc, &pal);
                        }
                    }
                }
            }
        });

        self.src_scroll_track = next_src_tr;
        self.res_scroll_track = next_res_tr;
        self.settings_scroll_track = next_set_tr;
    }

    pub(super) fn hit_test(&self, x: f32, y: f32) -> Option<MainHit> {
        self.hits
            .iter()
            .rev()
            .find(|hb| hb.contains(x, y))
            .map(|hb| hb.id)
    }
}

pub(super) fn make_ui_font(dpi: u32, pt: i32) -> HFONT {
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

pub(super) fn get_edit_text(hwnd: HWND) -> String {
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

pub(super) fn set_edit_text(hwnd: HWND, text: &str) {
    let w = HSTRING::from(text);
    unsafe {
        let _ = SetWindowTextW(hwnd, &w);
    }
}

pub(super) fn redraw_settings_children(hwnd: HWND) {
    unsafe {
        let _ = RedrawWindow(
            hwnd,
            None,
            None,
            RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW,
        );
    }
}

pub(super) fn create_edit_brush(rgb: u32) -> HBRUSH {
    unsafe { windows::Win32::Graphics::Gdi::CreateSolidBrush(COLORREF(rgb_to_colorref(rgb))) }
}

pub(super) fn toggle_targets(st: &MainViewState) -> [(MainHit, bool); 14] {
    [
        (
            MainHit::ToggleSuppressThinking,
            st.model_settings.cloud.suppress_thinking,
        ),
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
        (
            MainHit::ToggleUiaClipboardFallback,
            st.preferences.uia_clipboard_fallback,
        ),
        (
            MainHit::ToggleDragOcrBadge,
            st.preferences.drag_ocr_badge_enabled,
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

pub(super) fn hover_fade(hover_t: &HashMap<MainHit, f32>, hover: Option<MainHit>, id: MainHit) -> f32 {
    hover_t
        .get(&id)
        .copied()
        .unwrap_or(if hover == Some(id) { 1.0 } else { 0.0 })
}

pub(super) fn toggle_eased(toggle_t: &HashMap<MainHit, f32>, id: MainHit, on: bool) -> f32 {
    let u = toggle_t
        .get(&id)
        .copied()
        .unwrap_or(if on { 1.0 } else { 0.0 })
        .clamp(0.0, 1.0);
    u * u * (3.0 - 2.0 * u)
}

pub(super) fn main_hit_tooltip(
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
        MainHit::FavBtn => Some(if st.is_favourite { "取消收藏" } else { "收藏译文" }),
        MainHit::CopyBtn => Some(if st.copied_feedback { "已复制译文" } else { "复制译文" }),
        MainHit::SpeakBtn => Some("朗读译文"),
        MainHit::StopSpeakBtn => Some("停止朗读"),
        MainHit::CloudKeyEyeBtn => Some(if cloud_key_visible {
            "隐藏 API 密钥"
        } else {
            "显示 API 密钥"
        }),
        MainHit::ToggleSuppressThinking => {
            Some("对 Qwen3 / 豆包 / GLM / Gemini 等混合推理模型关闭思考链以加速翻译")
        }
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

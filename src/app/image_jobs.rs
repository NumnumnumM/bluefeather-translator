//! Unified screenshot capture, Vision-LLM direct image translation,
//! local PaddleOCR-VL / WinRT / Tesseract OCR, and LaTeX formula recognition pipelines.

use crate::app::types::{ActiveJob, App, AppEvent, JobCancel, JobOrigin, SpeakingRole};
use crate::core::backend::{TranslationBackend, VisionMode};
use crate::core::config::ModelSettings;
use crate::core::local_ocr_engine::{
    clean_paddle_ocr_output, LocalOcrEngine, LocalOcrTask, LOCAL_OCR_MAX_EDGE,
};
use crate::core::rich_text::RichText;
use crate::core::PRODUCT_NAME;
use crate::platform::screenshot::{
    can_passthrough_encoded_image, capture_region_bgra, capture_region_gray,
    check_tesseract_available, composite_bgra_over_white_to_gray, crop_shared_snapshots_bgra,
    crop_shared_snapshots_to_gray, decode_image_bytes_bgra, effective_dpi_for_rect,
    encode_bgra_to_png_bytes, probe_encoded_image_header, run_ocr_with_engine,
    run_ocr_with_engine_and_dpi, run_winrt_ocr_from_bgra,
    run_winrt_ocr_from_shared_snapshots, snapshot_all_monitors_shared, winrt_ocr_available,
    ImageInput as PlatformImageInput, SharedMonitorSnapshot, DEFAULT_VISION_MAX_EDGE,
};
use crate::ui::dialogs::show_error;
use crate::ui::overlay::{
    is_overlay_active, open_screen_overlay_for_kind_shared, OverlayCaptureKind,
};
use crate::ui::snip_pin::PinnedImage;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Instant;
use windows::Win32::Foundation::{BOOL, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmFlush, DwmSetWindowAttribute, DWMWA_TRANSITIONS_FORCEDISABLED,
};

pub(super) enum ImageInput {
    SharedSnapshots {
        snapshots: Arc<Vec<SharedMonitorSnapshot>>,
        bounds: RECT,
    },
    Encoded {
        bytes: Vec<u8>,
        mime: &'static str,
    },
    Pinned(PinnedImage),
    File(PathBuf),
    Bgra {
        width: i32,
        height: i32,
        bgra: Vec<u8>,
    },
}

impl ImageInput {
    /// Materialize `File` into `Encoded` (PNG/JPEG, zero decode) or `Bgra` (BMP/WebP).
    fn resolve_file(self) -> Result<Self, String> {
        match self {
            Self::File(path) => match PlatformImageInput::from_file(&path)? {
                PlatformImageInput::Encoded { bytes, mime } => Ok(Self::Encoded { bytes, mime }),
                PlatformImageInput::Bgra {
                    width,
                    height,
                    bgra,
                } => Ok(Self::Bgra {
                    width: width as i32,
                    height: height as i32,
                    bgra,
                }),
            },
            other => Ok(other),
        }
    }

    fn decode_bgra(self) -> Result<(i32, i32, Vec<u8>), String> {
        match self.resolve_file()? {
            Self::SharedSnapshots { snapshots, bounds } => {
                crop_shared_snapshots_bgra(&snapshots, bounds)
                    .or_else(|_| capture_region_bgra(bounds))
            }
            Self::Encoded { bytes, .. } => decode_image_bytes_bgra(&bytes),
            Self::Pinned(img) => Ok((img.width as i32, img.height as i32, img.bgra)),
            Self::Bgra {
                width,
                height,
                bgra,
            } => Ok((width, height, bgra)),
            Self::File(_) => unreachable!(),
        }
    }
}

enum ImageTranslateDest {
    Popup { cursor: POINT, dpi_hint: u32 },
    Main { label: String },
}

impl App {
    pub(super) fn check_ocr_available(&self) -> Result<(), String> {
        match self.preferences.ocr_engine.as_str() {
            "paddle_vl" => self.ocr_vl_engine.check_ready().map(|_| ()),
            "tesseract" => check_tesseract_available(&self.app_dir),
            "winrt" => {
                if winrt_ocr_available() {
                    Ok(())
                } else {
                    Err("当前系统未检测到可用的 Windows OCR 语言包，请在设置中切换为「自动」或「Tesseract」。".into())
                }
            }
            _ => {
                if winrt_ocr_available() {
                    Ok(())
                } else {
                    check_tesseract_available(&self.app_dir)
                }
            }
        }
    }

    fn should_try_vision(&self, settings: &ModelSettings) -> (VisionMode, bool) {
        let vision_mode = VisionMode::from_pref(&self.preferences.vision_mode);
        let prefer_paddle_vl =
            self.preferences.ocr_engine == "paddle_vl" && vision_mode != VisionMode::Always;
        let try_vision = !prefer_paddle_vl
            && TranslationBackend::new(settings, &self.cloud_pool).supports_vision(vision_mode);
        (vision_mode, try_vision)
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_image_translation_worker(
        &self,
        id: u64,
        cancel: JobCancel,
        input: ImageInput,
        model_settings: ModelSettings,
        vision_mode: VisionMode,
        try_vision: bool,
        dest: ImageTranslateDest,
    ) {
        let bridge = self.bridge.clone();
        let app_dir = self.app_dir.clone();
        let ocr_engine = self.preferences.ocr_engine.clone();
        let ocr_layout = self.preferences.ocr_layout.clone();
        let ocr_vl = Arc::clone(&self.ocr_vl_engine);
        let target_code = self.target_code.clone();
        let tone = self.preferences.tone.clone();
        let glossary = Arc::clone(&self.glossary);
        let cloud_pool = Arc::clone(&self.cloud_pool);
        let history = Arc::clone(&self.history);
        let save_history = self.preferences.history_enabled;
        let (origin, thread_name) = match &dest {
            ImageTranslateDest::Popup { .. } => (JobOrigin::Screenshot, "img-popup-worker"),
            ImageTranslateDest::Main { .. } => (JobOrigin::Main, "img-main-worker"),
        };

        let _ = thread::Builder::new().name(thread_name.into()).spawn(move || {
            let started = Instant::now();
            if cancel.is_cancelled() {
                bridge.send(AppEvent::TranslateCancelled { id, origin });
                return;
            }
            let input = match input.resolve_file() {
                Ok(v) => v,
                Err(e) => {
                    match &dest {
                        ImageTranslateDest::Popup { .. } => {
                            bridge.send(AppEvent::TranslateError {
                                id,
                                origin,
                                message: e,
                            });
                        }
                        ImageTranslateDest::Main { .. } => {
                            bridge.send(AppEvent::ImageOcrFinished { id, result: Err(e) });
                        }
                    }
                    return;
                }
            };

            let mut decoded_bgra: Option<(i32, i32, Vec<u8>)> = None;

            if try_vision {
                // Zero-decode fast path for opaque PNG/JPEG within DEFAULT_VISION_MAX_EDGE;
                // lazily decode/re-encode only when downscaling, alpha compositing, or raw BGRA.
                let vision_encoded: Result<std::borrow::Cow<'_, [u8]>, String> = match &input {
                    ImageInput::Encoded { bytes, .. }
                        if can_passthrough_encoded_image(bytes, DEFAULT_VISION_MAX_EDGE)
                            .is_some() =>
                    {
                        Ok(std::borrow::Cow::Borrowed(bytes.as_slice()))
                    }
                    ImageInput::Encoded { bytes, .. } => decode_image_bytes_bgra(bytes)
                        .and_then(|(w, h, bgra)| {
                            let png = encode_bgra_to_png_bytes(
                                w as u32,
                                h as u32,
                                &bgra,
                                DEFAULT_VISION_MAX_EDGE,
                            )?;
                            decoded_bgra = Some((w, h, bgra));
                            Ok(std::borrow::Cow::Owned(png))
                        }),
                    ImageInput::SharedSnapshots { snapshots, bounds } => {
                        crop_shared_snapshots_bgra(snapshots, *bounds)
                            .or_else(|_| capture_region_bgra(*bounds))
                            .and_then(|(w, h, bgra)| {
                                let png = encode_bgra_to_png_bytes(
                                    w as u32,
                                    h as u32,
                                    &bgra,
                                    DEFAULT_VISION_MAX_EDGE,
                                )?;
                                decoded_bgra = Some((w, h, bgra));
                                Ok(std::borrow::Cow::Owned(png))
                            })
                    }
                    ImageInput::Pinned(img) => encode_bgra_to_png_bytes(
                        img.width,
                        img.height,
                        &img.bgra,
                        DEFAULT_VISION_MAX_EDGE,
                    )
                    .map(std::borrow::Cow::Owned),
                    ImageInput::Bgra {
                        width,
                        height,
                        bgra,
                    } => encode_bgra_to_png_bytes(
                        *width as u32,
                        *height as u32,
                        bgra,
                        DEFAULT_VISION_MAX_EDGE,
                    )
                    .map(std::borrow::Cow::Owned),
                    ImageInput::File(_) => unreachable!(),
                };

                if let Ok(encoded_bytes) = vision_encoded {
                    let backend = TranslationBackend::new(&model_settings, &cloud_pool)
                        .with_cancel_token(cancel.token.clone());
                    let glossary_opt =
                        if glossary.entries.is_empty() && !glossary.protect_literals {
                            None
                        } else {
                            Some(glossary.as_ref())
                        };
                    let partial_status = match &dest {
                        ImageTranslateDest::Popup { .. } => "正在视觉直译…".to_string(),
                        ImageTranslateDest::Main { label } => format!("正在视觉直译：{label}…"),
                    };
                    let mut on_partial = |partial_str: &str| {
                        bridge.send(AppEvent::TranslatePartial {
                            id,
                            origin,
                            partial: RichText::plain(partial_str),
                            status: partial_status.clone(),
                        });
                    };
                    match backend.stream_translate_image(
                        vision_mode,
                        &encoded_bytes,
                        &target_code,
                        Some(&tone),
                        glossary_opt,
                        Some(&cancel.flag),
                        Some(&mut on_partial),
                    ) {
                        Ok(translated) => {
                            if cancel.is_cancelled() {
                                bridge.send(AppEvent::TranslateCancelled { id, origin });
                                return;
                            }
                            let (hist_src, done_src, hist_kind) = match &dest {
                                ImageTranslateDest::Popup { .. } => (
                                    RichText::plain("[截屏视觉直译]"),
                                    RichText::default(),
                                    "screenshot",
                                ),
                                ImageTranslateDest::Main { label } => {
                                    let s = RichText::plain(format!("[图片视觉直译] {label}"));
                                    (s.clone(), s, "window")
                                }
                            };
                            let res_rt = RichText::plain(translated);
                            let model_label = format!("云端视觉 · {}", model_settings.cloud.model);
                            let record_id = if save_history {
                                history
                                    .record(
                                        &hist_src,
                                        &res_rt,
                                        &target_code,
                                        &model_label,
                                        hist_kind,
                                        &[],
                                    )
                                    .ok()
                                    .flatten()
                            } else {
                                None
                            };
                            bridge.send(AppEvent::TranslateDone {
                                id,
                                origin,
                                source: done_src,
                                result: res_rt,
                                segments: Vec::new(),
                                target_code,
                                record_id,
                                favourite: false,
                                elapsed_ms: started.elapsed().as_millis() as u64,
                                cached: false,
                                tm_hit: false,
                                vision_used: true,
                            });
                            return;
                        }
                        Err(e) if e.is_cancelled() || cancel.is_cancelled() => {
                            bridge.send(AppEvent::TranslateCancelled { id, origin });
                            return;
                        }
                        Err(e) if e.is_vision_unsupported() => {
                            let status = match &dest {
                                ImageTranslateDest::Popup { .. } => "正在识别文字…".into(),
                                ImageTranslateDest::Main { label } => {
                                    format!("正在识别图片文字：{label}…")
                                }
                            };
                            bridge.send(AppEvent::TranslateWaiting { id, origin, status });
                        }
                        Err(e) => {
                            bridge.send(AppEvent::TranslateError {
                                id,
                                origin,
                                message: e.message().to_string(),
                            });
                            return;
                        }
                    }
                }
            }

            if cancel.is_cancelled() {
                match &dest {
                    ImageTranslateDest::Popup { .. } => {
                        bridge.send(AppEvent::TranslateCancelled { id, origin });
                    }
                    ImageTranslateDest::Main { .. } => bridge.send(AppEvent::ImageOcrFinished {
                        id,
                        result: Err("__cancelled__".into()),
                    }),
                }
                return;
            }
            let dpi_hint = match dest {
                ImageTranslateDest::Popup { dpi_hint, .. } => Some(dpi_hint),
                ImageTranslateDest::Main { .. } => None,
            };
            let ocr_res = if ocr_engine == "paddle_vl" {
                run_paddle_vl_ocr_input(
                    &ocr_vl,
                    input,
                    decoded_bgra,
                    LocalOcrTask::Ocr,
                    &cancel.flag,
                )
            } else {
                run_standard_ocr_for_input(
                    &app_dir,
                    input,
                    decoded_bgra,
                    &ocr_engine,
                    &ocr_layout,
                    dpi_hint,
                    &cancel.flag,
                )
            };
            match dest {
                ImageTranslateDest::Popup { cursor, .. } => {
                    bridge.send(AppEvent::OcrFallbackReady {
                        id,
                        cursor,
                        result: ocr_res,
                    });
                }
                ImageTranslateDest::Main { .. } => {
                    bridge.send(AppEvent::ImageOcrFinished { id, result: ocr_res });
                }
            }
        });
    }

    pub(super) fn begin_screenshot(&mut self, from_main_window: bool, ocr_only: bool) {
        let kind = if ocr_only {
            OverlayCaptureKind::OcrOnly
        } else {
            OverlayCaptureKind::Translate
        };
        self.begin_screenshot_for_kind(from_main_window, kind);
    }

    pub(super) fn begin_screenshot_for_kind(
        &mut self,
        from_main_window: bool,
        kind: OverlayCaptureKind,
    ) {
        if is_overlay_active() {
            return;
        }
        self.cancel_popup_job();
        let popup_was_visible = self.popup.is_visible();
        self.popup.dismiss();
        let quick_bar_was_visible = self
            .quick_bar
            .as_ref()
            .is_some_and(|qb| qb.is_visible());
        if let Some(ref qb) = self.quick_bar {
            qb.set_capture_hidden(true);
        }
        if from_main_window {
            // Suppress Win10/11 hide fade-out transition before hiding so 2 DWM frames
            // (~16–33ms) guarantee a ghost-free desktop snapshot without 160ms UI sleep.
            let hwnd = self.main_win.hwnd();
            let disable = BOOL(1);
            let enable = BOOL(0);
            unsafe {
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_TRANSITIONS_FORCEDISABLED,
                    (&disable as *const BOOL).cast(),
                    std::mem::size_of::<BOOL>() as u32,
                );
            }
            self.main_win.hide();
            unsafe {
                let _ = DwmFlush();
                let _ = DwmFlush();
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_TRANSITIONS_FORCEDISABLED,
                    (&enable as *const BOOL).cast(),
                    std::mem::size_of::<BOOL>() as u32,
                );
            }
        } else if quick_bar_was_visible || popup_was_visible {
            // Wait one DWM composition frame so hidden layered windows never ghost into BitBlt.
            unsafe {
                let _ = DwmFlush();
            }
        }

        let snapshots = Arc::new(snapshot_all_monitors_shared());
        let bridge = self.bridge.clone();

        let overlay_res = open_screen_overlay_for_kind_shared(kind, Some(snapshots), move |outcome| {
            bridge.send(AppEvent::OverlayCaptureFinished(outcome));
        });

        if let Err(e) = overlay_res {
            if let Some(ref qb) = self.quick_bar {
                qb.set_capture_hidden(false);
            }
            show_error(self.visible_modal_owner(), PRODUCT_NAME, &e);
        }
    }

    pub(super) fn handle_overlay_capture_finished(
        &mut self,
        outcome: Option<(
            OverlayCaptureKind,
            RECT,
            POINT,
            Arc<Vec<SharedMonitorSnapshot>>,
        )>,
    ) {
        if let Some(ref qb) = self.quick_bar {
            qb.set_capture_hidden(false);
        }
        let Some((kind, bounds, cursor, snapshots)) = outcome else {
            return;
        };
        match kind {
            OverlayCaptureKind::PinImage => {
                let cropped = crop_shared_snapshots_bgra(&snapshots, bounds)
                    .or_else(|_| capture_region_bgra(bounds))
                    .and_then(|(w, h, bgra)| PinnedImage::new(w as u32, h as u32, bgra));
                match cropped {
                    Ok(img) => {
                        if let Err(e) =
                            self.snip_pins
                                .pin_image(img, bounds.left, bounds.top, self.palette)
                        {
                            self.set_main_status(&e, true, false);
                        }
                    }
                    Err(e) => self.set_main_status(&e, true, false),
                }
            }
            OverlayCaptureKind::OcrFormula => {
                self.start_popup_formula_ocr(
                    ImageInput::SharedSnapshots { snapshots, bounds },
                    cursor,
                );
            }
            OverlayCaptureKind::OcrOnly => {
                self.start_popup_ocr_only(
                    ImageInput::SharedSnapshots { snapshots, bounds },
                    cursor,
                    "截屏识字",
                    "ocr-worker",
                );
            }
            OverlayCaptureKind::Translate => {
                let dpi = effective_dpi_for_rect(bounds);
                self.start_popup_image_translation(
                    ImageInput::SharedSnapshots { snapshots, bounds },
                    cursor,
                    dpi,
                );
            }
        }
    }

    pub(super) fn start_popup_image_translation(
        &mut self,
        source: ImageInput,
        cursor: POINT,
        dpi_hint: u32,
    ) {
        let profile = self.profiles.current();
        let (vision_mode, try_vision) = self.should_try_vision(&profile.settings);

        if !try_vision {
            if let Err(e) = self.check_ocr_available() {
                self.show_popup_error_card(cursor, "截屏翻译", e);
                return;
            }
        }

        self.cancel_popup_job();
        self.popup_word_card_stack.clear();
        let (id, cancel) = self.alloc_job();
        self.popup_job = Some(ActiveJob {
            id,
            cancel: cancel.clone(),
        });
        self.popup_segments.clear();
        self.popup_record_id = None;
        self.popup_favourite = false;
        self.popup_last_badge.clear();
        if matches!(
            self.speaking_role,
            SpeakingRole::PopupTranslation | SpeakingRole::PopupSource
        ) {
            self.set_speaking_role(SpeakingRole::None);
        } else {
            self.popup.set_speaking_state(false);
        }
        self.popup_is_screenshot = true;
        let is_paddle = self.preferences.ocr_engine == "paddle_vl";
        self.popup.start_card(
            RichText::default(),
            0,
            cursor.x,
            cursor.y,
            if try_vision {
                "截屏视觉直译"
            } else if is_paddle {
                "截屏公式翻译"
            } else {
                "截屏翻译"
            },
            if try_vision {
                "正在视觉直译…"
            } else if is_paddle {
                "正在离线公式 OCR 识别…"
            } else {
                "正在识别文字…"
            },
            true,
            false,
        );
        self.popup.set_target_code(&self.target_code);
        if is_paddle {
            self.arm_idle_timer();
        }

        self.spawn_image_translation_worker(
            id,
            cancel,
            source,
            profile.settings,
            vision_mode,
            try_vision,
            ImageTranslateDest::Popup { cursor, dpi_hint },
        );
    }

    pub(super) fn start_popup_ocr_copy_image(&mut self, img: PinnedImage, cursor: POINT) {
        self.start_popup_ocr_only(ImageInput::Pinned(img), cursor, "贴图识字", "snip-ocr-copy");
    }

    fn start_popup_ocr_only(
        &mut self,
        source: ImageInput,
        cursor: POINT,
        heading: &str,
        thread_name: &'static str,
    ) {
        if let Err(e) = self.check_ocr_available() {
            self.show_popup_error_card(cursor, heading, e);
            return;
        }
        self.cancel_popup_job();
        let (ocr_id, ocr_cancel) = self.alloc_job();
        self.ocr_job = Some(ActiveJob {
            id: ocr_id,
            cancel: ocr_cancel.clone(),
        });
        let eng = self.preferences.ocr_engine.clone();
        self.popup.start_card(
            RichText::default(),
            0,
            cursor.x,
            cursor.y,
            heading,
            if eng == "paddle_vl" {
                "正在离线公式 OCR 识别…"
            } else {
                "正在识别文字…"
            },
            false,
            false,
        );
        if eng == "paddle_vl" {
            self.arm_idle_timer();
        }
        let bridge = self.bridge.clone();
        let app_dir = self.app_dir.clone();
        let layout = self.preferences.ocr_layout.clone();
        let ocr_vl = Arc::clone(&self.ocr_vl_engine);
        let _ = thread::Builder::new().name(thread_name.into()).spawn(move || {
            let result = if ocr_cancel.is_cancelled() {
                Err("__cancelled__".into())
            } else if eng == "paddle_vl" {
                source.resolve_file().and_then(|resolved| {
                    run_paddle_vl_ocr_input(
                        &ocr_vl,
                        resolved,
                        None,
                        LocalOcrTask::Ocr,
                        &ocr_cancel.flag,
                    )
                })
            } else {
                let dpi_hint = match &source {
                    ImageInput::SharedSnapshots { bounds, .. } => {
                        Some(effective_dpi_for_rect(*bounds))
                    }
                    _ => None,
                };
                source.resolve_file().and_then(|resolved| {
                    run_standard_ocr_for_input(
                        &app_dir,
                        resolved,
                        None,
                        &eng,
                        &layout,
                        dpi_hint,
                        &ocr_cancel.flag,
                    )
                })
            };
            bridge.send(AppEvent::OcrFinished {
                ocr_id,
                cursor,
                ocr_only: true,
                is_formula: false,
                result,
            });
        });
    }

    pub(super) fn start_popup_formula_ocr(&mut self, source: ImageInput, cursor: POINT) {
        let local_ready = self.ocr_vl_engine.check_ready();
        let profile = self.profiles.current();
        let vision_mode = VisionMode::from_pref(&self.preferences.vision_mode);
        let use_local = local_ready.is_ok();
        let use_cloud_vision = !use_local
            && TranslationBackend::new(&profile.settings, &self.cloud_pool)
                .supports_vision(vision_mode);

        if !use_local && !use_cloud_vision {
            self.cancel_popup_job();
            let base_err = local_ready.err().unwrap_or_default();
            let hint = if base_err.is_empty() {
                "尚未配置公式识别引擎。\n请前往「设置 → 模型与提示词 → 管理本地模型」下载离线公式引擎（PaddleOCR-VL-1.8），或切换到支持视觉的云端模型后再试。"
                    .to_string()
            } else {
                format!("{base_err}\n（或切换到支持视觉的云端模型以直接识别公式。）")
            };
            self.show_popup_error_card(cursor, "公式识别 (LaTeX)", hint);
            return;
        }

        self.cancel_popup_job();
        let (ocr_id, ocr_cancel) = self.alloc_job();
        self.ocr_job = Some(ActiveJob {
            id: ocr_id,
            cancel: ocr_cancel.clone(),
        });
        // Heading contains "公式", which immediately pre-warms WebView2 in parallel with OCR
        // so KaTeX renders in-place on Frame 0 without RichEdit flash.
        self.popup.start_card(
            RichText::default(),
            0,
            cursor.x,
            cursor.y,
            "公式识别 (LaTeX)",
            if use_local {
                "正在离线识别数学公式…"
            } else {
                "正在通过云端视觉识别数学公式…"
            },
            false,
            false,
        );
        if use_local {
            self.arm_idle_timer();
        }
        let bridge = self.bridge.clone();
        let ocr_vl = Arc::clone(&self.ocr_vl_engine);
        let model_settings = profile.settings;
        let cloud_pool = Arc::clone(&self.cloud_pool);
        let _ = thread::Builder::new().name("formula-ocr".into()).spawn(move || {
            let result = if ocr_cancel.is_cancelled() {
                Err("__cancelled__".into())
            } else if use_local {
                source.resolve_file().and_then(|resolved| {
                    run_paddle_vl_ocr_input(
                        &ocr_vl,
                        resolved,
                        None,
                        LocalOcrTask::Formula,
                        &ocr_cancel.flag,
                    )
                })
            } else {
                let encoded_res: Result<Vec<u8>, String> =
                    source.resolve_file().and_then(|resolved| match resolved {
                        ImageInput::Encoded { bytes, .. }
                            if can_passthrough_encoded_image(&bytes, DEFAULT_VISION_MAX_EDGE)
                                .is_some() =>
                        {
                            Ok(bytes)
                        }
                        other => {
                            let (w, h, bgra) = other.decode_bgra()?;
                            encode_bgra_to_png_bytes(
                                w.max(0) as u32,
                                h.max(0) as u32,
                                &bgra,
                                DEFAULT_VISION_MAX_EDGE,
                            )
                        }
                    });
                match encoded_res {
                    Ok(img_bytes) => {
                        let backend = TranslationBackend::new(&model_settings, &cloud_pool)
                            .with_cancel_token(ocr_cancel.token.clone());
                        match backend.recognize_formula_image(
                            vision_mode,
                            &img_bytes,
                            Some(&ocr_cancel.flag),
                        ) {
                            Ok(raw) => {
                                let cleaned = clean_paddle_ocr_output(&raw, LocalOcrTask::Formula);
                                if cleaned.is_empty() {
                                    Err("未在截图中识别到数学公式。".into())
                                } else {
                                    Ok(cleaned)
                                }
                            }
                            Err(e) if e.is_cancelled() || ocr_cancel.is_cancelled() => {
                                Err("__cancelled__".into())
                            }
                            Err(e) if e.is_vision_unsupported() => Err(
                                "当前云端模型不支持视觉公式识别。\n请前往「设置 → 模型与提示词 → 管理本地模型」下载离线公式引擎（PaddleOCR-VL-1.8），或切换支持视觉的云端模型。"
                                    .into(),
                            ),
                            Err(e) => Err(e.message().to_string()),
                        }
                    }
                    Err(e) => Err(e),
                }
            };
            bridge.send(AppEvent::OcrFinished {
                ocr_id,
                cursor,
                ocr_only: true,
                is_formula: true,
                result,
            });
        });
    }

    pub(super) fn begin_image_file_ocr(&mut self, image_path: PathBuf) {
        let file_name = image_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| image_path.to_string_lossy().into_owned());
        self.start_main_image_translation(ImageInput::File(image_path), file_name);
    }

    pub(super) fn begin_clipboard_encoded_image_ocr(
        &mut self,
        bytes: Vec<u8>,
        mime: &'static str,
    ) {
        let label = match probe_encoded_image_header(&bytes) {
            Some(probe) => format!("剪贴板图片（{}×{}）", probe.width, probe.height),
            None => "剪贴板图片".into(),
        };
        self.start_main_image_translation(ImageInput::Encoded { bytes, mime }, label);
    }

    pub(super) fn begin_clipboard_image_ocr(&mut self, width: i32, height: i32, bgra: Vec<u8>) {
        self.start_main_image_translation(
            ImageInput::Bgra {
                width,
                height,
                bgra,
            },
            format!("剪贴板图片（{width}×{height}）"),
        );
    }

    pub(super) fn start_main_image_translation(&mut self, source: ImageInput, label: String) {
        let profile = self.profiles.current();
        let (vision_mode, try_vision) = self.should_try_vision(&profile.settings);

        if !try_vision {
            if let Err(e) = self.check_ocr_available() {
                self.set_main_status(&e, true, false);
                return;
            }
        }

        self.cancel_main_job();
        let (id, cancel) = self.alloc_job();
        self.main_job = Some(ActiveJob {
            id,
            cancel: cancel.clone(),
        });
        self.main_is_polish = false;
        self.main_is_word_card = false;
        self.main_segments.clear();
        self.main_record_id = None;
        self.main_favourite = false;
        let ocr_is_paddle = self.preferences.ocr_engine == "paddle_vl";
        self.main_win.with_state(|s| {
            s.settings_open = false;
            s.translating = true;
            s.is_polish_result = false;
            s.result_badge.clear();
            s.status_text = if try_vision {
                format!("正在视觉直译图片：{label}…")
            } else if ocr_is_paddle {
                format!("正在离线公式 OCR 识别：{label}…")
            } else {
                format!("正在识别图片文字：{label}…")
            };
            s.status_is_error = false;
            s.status_is_success = false;
        });
        if try_vision {
            self.prepare_main_result_preview_for_job(true);
            self.main_win.with_state(|s| s.result_can_preview = true);
            self.main_win.set_result_compact(false);
            self.main_win.set_result_rich(&RichText::default());
        }
        if ocr_is_paddle {
            self.arm_idle_timer();
        }

        self.spawn_image_translation_worker(
            id,
            cancel,
            source,
            profile.settings,
            vision_mode,
            try_vision,
            ImageTranslateDest::Main { label },
        );
    }
}

// ---------------------------------------------------------------------------
// OCR Helper Pipeline
// ---------------------------------------------------------------------------

fn run_paddle_vl_ocr_input(
    ocr_vl: &LocalOcrEngine,
    source: ImageInput,
    cached_bgra: Option<(i32, i32, Vec<u8>)>,
    task: LocalOcrTask,
    cancel: &AtomicBool,
) -> Result<String, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("__cancelled__".into());
    }
    if let ImageInput::Encoded { ref bytes, mime } = source {
        if can_passthrough_encoded_image(bytes, LOCAL_OCR_MAX_EDGE).is_some() {
            return match ocr_vl.recognize_image(bytes, mime, task, Some(cancel)) {
                Err(_) if cancel.load(Ordering::Relaxed) => Err("__cancelled__".into()),
                other => other,
            };
        }
    }
    let (w, h, bgra) = match cached_bgra {
        Some(v) => v,
        None => source.decode_bgra()?,
    };
    if cancel.load(Ordering::Relaxed) {
        return Err("__cancelled__".into());
    }
    match ocr_vl.recognize_bgra(w.max(0) as u32, h.max(0) as u32, &bgra, task, Some(cancel)) {
        Err(_) if cancel.load(Ordering::Relaxed) => Err("__cancelled__".into()),
        other => other,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_standard_ocr(
    app_dir: &Path,
    width: i32,
    height: i32,
    gray: &[u8],
    engine_pref: &str,
    layout: &str,
    dpi_hint: Option<u32>,
    cancel: &AtomicBool,
) -> Result<String, String> {
    if let Some(dpi) = dpi_hint {
        run_ocr_with_engine_and_dpi(
            app_dir,
            width,
            height,
            gray,
            engine_pref,
            layout,
            dpi,
            Some(cancel),
        )
    } else {
        run_ocr_with_engine(app_dir, width, height, gray, engine_pref, layout, Some(cancel))
    }
}

#[allow(clippy::too_many_arguments)]
fn run_standard_ocr_for_input(
    app_dir: &Path,
    source: ImageInput,
    cached_bgra: Option<(i32, i32, Vec<u8>)>,
    engine_pref: &str,
    layout: &str,
    dpi_hint: Option<u32>,
    cancel: &AtomicBool,
) -> Result<String, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("__cancelled__".into());
    }
    let prefer_winrt =
        (engine_pref == "winrt" || engine_pref == "auto") && winrt_ocr_available();

    if let ImageInput::SharedSnapshots {
        ref snapshots,
        bounds,
    } = source
    {
        if prefer_winrt {
            match run_winrt_ocr_from_shared_snapshots(snapshots, bounds, Some(cancel)) {
                Ok(text) => return Ok(text),
                Err(_) if cancel.load(Ordering::Relaxed) => return Err("__cancelled__".into()),
                Err(e) if engine_pref == "winrt" => return Err(e),
                Err(_) => {
                    // Auto mode falls back cleanly to Tesseract via direct shared-DIB grayscale crop.
                }
            }
        }
        let (w, h, gray) = crop_shared_snapshots_to_gray(snapshots, bounds)
            .or_else(|_| capture_region_gray(bounds))?;
        if cancel.load(Ordering::Relaxed) {
            return Err("__cancelled__".into());
        }
        let eff_dpi = dpi_hint.unwrap_or_else(|| effective_dpi_for_rect(bounds));
        let eff_engine = if engine_pref == "auto" && prefer_winrt {
            "tesseract"
        } else {
            engine_pref
        };
        return run_standard_ocr(app_dir, w, h, &gray, eff_engine, layout, Some(eff_dpi), cancel);
    }

    let (w, h, bgra) = match cached_bgra {
        Some(v) => v,
        None => source.decode_bgra()?,
    };
    if cancel.load(Ordering::Relaxed) {
        return Err("__cancelled__".into());
    }
    if prefer_winrt {
        match run_winrt_ocr_from_bgra(w, h, &bgra, Some(cancel)) {
            Ok(text) => return Ok(text),
            Err(_) if cancel.load(Ordering::Relaxed) => return Err("__cancelled__".into()),
            Err(e) if engine_pref == "winrt" => return Err(e),
            Err(_) => {}
        }
    }
    let gray = composite_bgra_over_white_to_gray(&bgra, false);
    if cancel.load(Ordering::Relaxed) {
        return Err("__cancelled__".into());
    }
    let eff_engine = if engine_pref == "auto" && prefer_winrt {
        "tesseract"
    } else {
        engine_pref
    };
    run_standard_ocr(app_dir, w, h, &gray, eff_engine, layout, dpi_hint, cancel)
}

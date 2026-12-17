//! In-App Local Model Manager Dialog (`本地模型管理`) — manage Hy-MT2-1.8B / Hy-MT2-7B
//! & local GGUF models with disk usage display, one-click switch, delete, and resumable
//! WinHTTP background downloads with live cobalt progress bar.

use super::host::{repaint_hwnd, run_fluent_dialog, FluentDialogModel};
use super::message::{confirm_yes_no, show_error};
use crate::core::config::load_preferences;
use crate::core::model_manager::{
    delete_local_ocr_model, download_local_ocr_model_with_proxy,
    download_model_from_sources_with_proxy, format_size_human, inspect_local_ocr_model,
    scan_local_models, user_models_dir, user_ocr_models_dir, LocalModelInfo, LocalOcrModelStatus,
    MODEL_CATALOG, PADDLE_OCR_VL_SPEC,
};
use crate::platform::theme::open_shell_target;
use crate::platform::winhttp::ProxyMode;
use crate::ui::d2d::{BtnStyle, Canvas, HitBox, IconKind};
use crate::ui::palette::Palette;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer};

const DL_TIMER_ID: usize = 91;

struct DownloadJob {
    catalog_id: &'static str,
    is_ocr_model: bool,
    downloaded: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    done: Arc<Mutex<Option<Result<PathBuf, String>>>>,
}

struct ModelManagerModel {
    app_dir: PathBuf,
    active_path: Option<PathBuf>,
    local_models: Vec<LocalModelInfo>,
    ocr_model: LocalOcrModelStatus,
    selected_out: Rc<RefCell<Option<PathBuf>>>,
    download: Option<DownloadJob>,
    status: String,
    status_err: bool,
}

impl Drop for ModelManagerModel {
    fn drop(&mut self) {
        if let Some(ref job) = self.download {
            job.cancel.store(true, Ordering::Relaxed);
        }
    }
}

impl ModelManagerModel {
    fn refresh(&mut self) {
        self.local_models = scan_local_models(&self.app_dir);
        self.ocr_model = inspect_local_ocr_model(&self.app_dir);
    }

    fn find_local(&self, file_name: &str) -> Option<&LocalModelInfo> {
        self.local_models
            .iter()
            .find(|m| m.file_name.eq_ignore_ascii_case(file_name))
    }

    fn is_active(&self, path: &Path) -> bool {
        self.active_path
            .as_ref()
            .is_some_and(|a| a.eq_ignore_ascii_case_path(path))
    }

    fn start_download(&mut self, hwnd: HWND, idx: usize) {
        if self.download.is_some() {
            return;
        }
        let cat = MODEL_CATALOG[idx];
        let dl = Arc::new(AtomicU64::new(0));
        let tot = Arc::new(AtomicU64::new(cat.approx_size_mb * 1024 * 1024));
        let cancel = Arc::new(AtomicBool::new(false));
        let done: Arc<Mutex<Option<Result<PathBuf, String>>>> = Arc::new(Mutex::new(None));

        let dl_bg = Arc::clone(&dl);
        let tot_bg = Arc::clone(&tot);
        let cancel_bg = Arc::clone(&cancel);
        let done_bg = Arc::clone(&done);
        let dest = user_models_dir();
        let proxy_mode = ProxyMode::from_pref(&load_preferences(None).proxy_mode);
        std::thread::spawn(move || {
            let mut cb = |d: u64, t: u64| {
                dl_bg.store(d, Ordering::Relaxed);
                if t > 0 {
                    tot_bg.store(t, Ordering::Relaxed);
                }
            };
            let res = download_model_from_sources_with_proxy(
                cat.candidate_urls(),
                cat.file_name,
                &dest,
                cat.expected_sha256,
                proxy_mode,
                &cancel_bg,
                &mut cb,
            );
            *done_bg.lock().unwrap() = Some(res);
        });

        self.download = Some(DownloadJob {
            catalog_id: cat.id,
            is_ocr_model: false,
            downloaded: dl,
            total: tot,
            cancel,
            done,
        });
        self.status = format!("正在下载 {}（支持断点续传）…", cat.file_name);
        self.status_err = false;
        unsafe {
            let _ = SetTimer(hwnd, DL_TIMER_ID, 80, None);
        }
    }

    fn start_ocr_download(&mut self, hwnd: HWND) {
        if self.download.is_some() {
            return;
        }
        let dl = Arc::new(AtomicU64::new(0));
        let tot = Arc::new(AtomicU64::new(PADDLE_OCR_VL_SPEC.total_size_bytes()));
        let cancel = Arc::new(AtomicBool::new(false));
        let done: Arc<Mutex<Option<Result<PathBuf, String>>>> = Arc::new(Mutex::new(None));

        let dl_bg = Arc::clone(&dl);
        let tot_bg = Arc::clone(&tot);
        let cancel_bg = Arc::clone(&cancel);
        let done_bg = Arc::clone(&done);
        let dest = user_ocr_models_dir();
        let proxy_mode = ProxyMode::from_pref(&load_preferences(None).proxy_mode);
        std::thread::spawn(move || {
            let mut cb = |d: u64, t: u64| {
                dl_bg.store(d, Ordering::Relaxed);
                if t > 0 {
                    tot_bg.store(t, Ordering::Relaxed);
                }
            };
            let res = download_local_ocr_model_with_proxy(
                &dest,
                &PADDLE_OCR_VL_SPEC,
                proxy_mode,
                &cancel_bg,
                &mut cb,
            )
            .map(|(model_path, _mmproj)| model_path);
            *done_bg.lock().unwrap() = Some(res);
        });

        self.download = Some(DownloadJob {
            catalog_id: PADDLE_OCR_VL_SPEC.id,
            is_ocr_model: true,
            downloaded: dl,
            total: tot,
            cancel,
            done,
        });
        self.status =
            "正在从 ModelScope 下载 PaddleOCR-VL-1.8 双文件（模型 + 视觉编码器，支持断点续传）…"
                .into();
        self.status_err = false;
        unsafe {
            let _ = SetTimer(hwnd, DL_TIMER_ID, 80, None);
        }
    }
}

trait PathEqIgnoreCase {
    fn eq_ignore_ascii_case_path(&self, other: &Path) -> bool;
}

impl PathEqIgnoreCase for Path {
    fn eq_ignore_ascii_case_path(&self, other: &Path) -> bool {
        self.to_string_lossy()
            .eq_ignore_ascii_case(&other.to_string_lossy())
    }
}

impl FluentDialogModel for ModelManagerModel {
    fn paint(
        &mut self,
        c: &mut Canvas<'_>,
        w: f32,
        h: f32,
        sc: f32,
        dpi: u32,
        pal: Palette,
        hover: Option<u32>,
        pressed: Option<u32>,
        hits: &mut Vec<HitBox<u32>>,
    ) {
        let pad_x = 24.0 * sc;

        c.draw_text(
            "本地模型管理（GGUF）",
            D2D_RECT_F {
                left: pad_x,
                top: 18.0 * sc,
                right: w - 150.0 * sc,
                bottom: 44.0 * sc,
            },
            16.0 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        let dir_r = D2D_RECT_F {
            left: w - pad_x - 114.0 * sc,
            top: 15.0 * sc,
            right: w - pad_x,
            bottom: 45.0 * sc,
        };
        c.draw_pill_button(
            dir_r,
            "打开模型目录",
            None,
            BtnStyle::Secondary,
            hover == Some(2),
            pressed == Some(2),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox {
            id: 2,
            rect: dir_r,
            enabled: true,
        });

        let mut y = 58.0 * sc;
        // Official Hy-MT2 Catalog Cards
        for (i, cat) in MODEL_CATALOG.iter().enumerate() {
            let card = D2D_RECT_F {
                left: pad_x,
                top: y,
                right: w - pad_x,
                bottom: y + 108.0 * sc,
            };
            let local = self.find_local(cat.file_name).cloned();
            let active = local.as_ref().is_some_and(|m| self.is_active(&m.path));
            c.draw_card(
                card,
                12.0 * sc,
                pal.card,
                pal.border,
                pal.dark,
            );
            c.draw_text(
                cat.display_name,
                D2D_RECT_F {
                    left: card.left + 18.0 * sc,
                    top: card.top + 16.0 * sc,
                    right: card.right - 224.0 * sc,
                    bottom: card.top + 38.0 * sc,
                },
                14.0 * sc,
                2,
                0,
                pal.ink,
                false,
            );
            c.draw_text(
                cat.description,
                D2D_RECT_F {
                    left: card.left + 18.0 * sc,
                    top: card.top + 42.0 * sc,
                    right: card.right - 216.0 * sc,
                    bottom: card.top + 62.0 * sc,
                },
                11.5 * sc,
                0,
                0,
                pal.muted,
                false,
            );

            let is_downloading_this = self
                .download
                .as_ref()
                .is_some_and(|j| j.catalog_id == cat.id);

            if is_downloading_this {
                if let Some(ref job) = self.download {
                    let dl = job.downloaded.load(Ordering::Relaxed);
                    let tot = job.total.load(Ordering::Relaxed).max(1);
                    let frac = (dl as f32 / tot as f32).clamp(0.0, 1.0);
                    let bar = D2D_RECT_F {
                        left: card.left + 18.0 * sc,
                        top: card.top + 76.0 * sc,
                        right: card.right - 134.0 * sc,
                        bottom: card.top + 84.0 * sc,
                    };
                    c.fill_round_rect(bar, 4.0 * sc, pal.subtle, 1.0);
                    let fill = D2D_RECT_F {
                        left: bar.left,
                        top: bar.top,
                        right: bar.left + (bar.right - bar.left) * frac,
                        bottom: bar.bottom,
                    };
                    c.fill_round_rect(fill, 4.0 * sc, pal.accent, 1.0);
                    c.draw_text(
                        &format!(
                            "{} / {} ({:.0}%)",
                            format_size_human(dl),
                            format_size_human(tot),
                            frac * 100.0
                        ),
                        D2D_RECT_F {
                            left: card.right - 128.0 * sc,
                            top: card.top + 68.0 * sc,
                            right: card.right - 18.0 * sc,
                            bottom: card.top + 92.0 * sc,
                        },
                        11.0 * sc,
                        1,
                        2,
                        pal.accent_text,
                        false,
                    );
                }
                let cancel_dl = D2D_RECT_F {
                    left: card.right - 18.0 * sc - 98.0 * sc,
                    top: card.top + 20.0 * sc,
                    right: card.right - 18.0 * sc,
                    bottom: card.top + 50.0 * sc,
                };
                c.draw_pill_button(
                    cancel_dl,
                    "取消下载",
                    None,
                    BtnStyle::Secondary,
                    hover == Some(99),
                    pressed == Some(99),
                    false,
                    dpi,
                    &pal,
                );
                hits.push(HitBox {
                    id: 99,
                    rect: cancel_dl,
                    enabled: true,
                });
            } else if let Some(ref m) = local {
                let badge = D2D_RECT_F {
                    left: card.left + 18.0 * sc,
                    top: card.top + 72.0 * sc,
                    right: card.left + 280.0 * sc,
                    bottom: card.top + 94.0 * sc,
                };
                c.draw_text(
                    &format!(
                        "{} · 已下载 {}",
                        if active { "● 当前正在使用" } else { "已就绪" },
                        format_size_human(m.size_bytes)
                    ),
                    badge,
                    11.2 * sc,
                    1,
                    0,
                    if active { pal.success } else { pal.accent_text },
                    false,
                );
                let del_r = D2D_RECT_F {
                    left: card.right - 18.0 * sc - 70.0 * sc,
                    top: card.top + 38.0 * sc,
                    right: card.right - 18.0 * sc,
                    bottom: card.top + 70.0 * sc,
                };
                let use_r = D2D_RECT_F {
                    left: del_r.left - 10.0 * sc - 92.0 * sc,
                    top: card.top + 38.0 * sc,
                    right: del_r.left - 10.0 * sc,
                    bottom: card.top + 70.0 * sc,
                };
                c.draw_pill_button(
                    use_r,
                    if active { "当前模型" } else { "切换使用" },
                    None,
                    if active {
                        BtnStyle::SoftAccent
                    } else {
                        BtnStyle::Primary
                    },
                    hover == Some(100 + i as u32),
                    pressed == Some(100 + i as u32),
                    active,
                    dpi,
                    &pal,
                );
                c.draw_pill_button(
                    del_r,
                    "删除",
                    None,
                    BtnStyle::Secondary,
                    hover == Some(200 + i as u32),
                    pressed == Some(200 + i as u32),
                    active || self.download.is_some(),
                    dpi,
                    &pal,
                );
                hits.push(HitBox {
                    id: 100 + i as u32,
                    rect: use_r,
                    enabled: !active,
                });
                hits.push(HitBox {
                    id: 200 + i as u32,
                    rect: del_r,
                    enabled: !active && self.download.is_none(),
                });
            } else {
                let dl_r = D2D_RECT_F {
                    left: card.right - 18.0 * sc - 112.0 * sc,
                    top: card.top + 38.0 * sc,
                    right: card.right - 18.0 * sc,
                    bottom: card.top + 70.0 * sc,
                };
                c.draw_pill_button(
                    dl_r,
                    "下载模型",
                    Some(IconKind::Model),
                    BtnStyle::SoftAccent,
                    hover == Some(300 + i as u32),
                    pressed == Some(300 + i as u32),
                    self.download.is_some(),
                    dpi,
                    &pal,
                );
                hits.push(HitBox {
                    id: 300 + i as u32,
                    rect: dl_r,
                    enabled: self.download.is_none(),
                });
                c.draw_text(
                    "未下载 · 支持 HTTP 断点续传",
                    D2D_RECT_F {
                        left: card.left + 18.0 * sc,
                        top: card.top + 72.0 * sc,
                        right: card.left + 280.0 * sc,
                        bottom: card.top + 94.0 * sc,
                    },
                    11.2 * sc,
                    0,
                    0,
                    pal.muted,
                    false,
                );
            }
            y += 122.0 * sc;
        }

        // Dedicated Offline Formula / Document OCR Model Card (PaddleOCR-VL-1.8 GGUF + mmproj)
        {
            let card = D2D_RECT_F {
                left: pad_x,
                top: y,
                right: w - pad_x,
                bottom: y + 108.0 * sc,
            };
            c.draw_card(card, 12.0 * sc, pal.card, pal.border, pal.dark);
            c.draw_text(
                PADDLE_OCR_VL_SPEC.display_name,
                D2D_RECT_F {
                    left: card.left + 18.0 * sc,
                    top: card.top + 16.0 * sc,
                    right: card.right - 224.0 * sc,
                    bottom: card.top + 38.0 * sc,
                },
                14.0 * sc,
                2,
                0,
                pal.ink,
                false,
            );
            c.draw_text(
                PADDLE_OCR_VL_SPEC.description,
                D2D_RECT_F {
                    left: card.left + 18.0 * sc,
                    top: card.top + 42.0 * sc,
                    right: card.right - 150.0 * sc,
                    bottom: card.top + 62.0 * sc,
                },
                11.5 * sc,
                0,
                0,
                pal.muted,
                false,
            );

            let is_downloading_ocr = self
                .download
                .as_ref()
                .is_some_and(|j| j.is_ocr_model);

            if is_downloading_ocr {
                if let Some(ref job) = self.download {
                    let dl = job.downloaded.load(Ordering::Relaxed);
                    let tot = job.total.load(Ordering::Relaxed).max(1);
                    let frac = (dl as f32 / tot as f32).clamp(0.0, 1.0);
                    let bar = D2D_RECT_F {
                        left: card.left + 18.0 * sc,
                        top: card.top + 76.0 * sc,
                        right: card.right - 134.0 * sc,
                        bottom: card.top + 84.0 * sc,
                    };
                    c.fill_round_rect(bar, 4.0 * sc, pal.subtle, 1.0);
                    let fill = D2D_RECT_F {
                        left: bar.left,
                        top: bar.top,
                        right: bar.left + (bar.right - bar.left) * frac,
                        bottom: bar.bottom,
                    };
                    c.fill_round_rect(fill, 4.0 * sc, pal.accent, 1.0);
                    c.draw_text(
                        &format!(
                            "{} / {} ({:.0}%)",
                            format_size_human(dl),
                            format_size_human(tot),
                            frac * 100.0
                        ),
                        D2D_RECT_F {
                            left: card.right - 128.0 * sc,
                            top: card.top + 68.0 * sc,
                            right: card.right - 18.0 * sc,
                            bottom: card.top + 92.0 * sc,
                        },
                        11.0 * sc,
                        1,
                        2,
                        pal.accent_text,
                        false,
                    );
                }
                let cancel_dl = D2D_RECT_F {
                    left: card.right - 18.0 * sc - 98.0 * sc,
                    top: card.top + 20.0 * sc,
                    right: card.right - 18.0 * sc,
                    bottom: card.top + 50.0 * sc,
                };
                c.draw_pill_button(
                    cancel_dl,
                    "取消下载",
                    None,
                    BtnStyle::Secondary,
                    hover == Some(99),
                    pressed == Some(99),
                    false,
                    dpi,
                    &pal,
                );
                hits.push(HitBox {
                    id: 99,
                    rect: cancel_dl,
                    enabled: true,
                });
            } else if self.ocr_model.installed {
                c.draw_text(
                    &format!(
                        "● 已就绪（GGUF + 视觉编码器）· {}",
                        format_size_human(self.ocr_model.total_size_bytes)
                    ),
                    D2D_RECT_F {
                        left: card.left + 18.0 * sc,
                        top: card.top + 72.0 * sc,
                        right: card.right - 110.0 * sc,
                        bottom: card.top + 94.0 * sc,
                    },
                    11.2 * sc,
                    1,
                    0,
                    pal.success,
                    false,
                );
                let del_r = D2D_RECT_F {
                    left: card.right - 18.0 * sc - 70.0 * sc,
                    top: card.top + 38.0 * sc,
                    right: card.right - 18.0 * sc,
                    bottom: card.top + 70.0 * sc,
                };
                c.draw_pill_button(
                    del_r,
                    "删除",
                    None,
                    BtnStyle::Secondary,
                    hover == Some(502),
                    pressed == Some(502),
                    self.download.is_some(),
                    dpi,
                    &pal,
                );
                hits.push(HitBox {
                    id: 502,
                    rect: del_r,
                    enabled: self.download.is_none(),
                });
            } else {
                let dl_r = D2D_RECT_F {
                    left: card.right - 18.0 * sc - 112.0 * sc,
                    top: card.top + 38.0 * sc,
                    right: card.right - 18.0 * sc,
                    bottom: card.top + 70.0 * sc,
                };
                c.draw_pill_button(
                    dl_r,
                    "下载模型",
                    Some(IconKind::Model),
                    BtnStyle::SoftAccent,
                    hover == Some(501),
                    pressed == Some(501),
                    self.download.is_some(),
                    dpi,
                    &pal,
                );
                hits.push(HitBox {
                    id: 501,
                    rect: dl_r,
                    enabled: self.download.is_none(),
                });
                c.draw_text(
                    "未下载 · ModelScope 国内直连 + SHA-256 校验，支持断点续传",
                    D2D_RECT_F {
                        left: card.left + 18.0 * sc,
                        top: card.top + 72.0 * sc,
                        right: card.right - 140.0 * sc,
                        bottom: card.top + 94.0 * sc,
                    },
                    11.2 * sc,
                    0,
                    0,
                    pal.muted,
                    false,
                );
            }
            y += 122.0 * sc;
        }

        // Custom / extra local GGUF summary card
        let extras: Vec<&LocalModelInfo> = self
            .local_models
            .iter()
            .filter(|m| m.catalog_id.is_none())
            .collect();
        let extra_card = D2D_RECT_F {
            left: pad_x,
            top: y,
            right: w - pad_x,
            bottom: (h - 80.0 * sc).max(y + 88.0 * sc),
        };
        c.draw_card(extra_card, 12.0 * sc, pal.card, pal.border, pal.dark);
        c.draw_text(
            &format!("其他本地 GGUF 模型（{} 个）", extras.len()),
            D2D_RECT_F {
                left: extra_card.left + 18.0 * sc,
                top: extra_card.top + 14.0 * sc,
                right: extra_card.right - 18.0 * sc,
                bottom: extra_card.top + 34.0 * sc,
            },
            13.0 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        if extras.is_empty() {
            c.draw_text(
                "将任意兼容 llama.cpp 的 .gguf 文件放入模型目录，即可在此直接切换。",
                D2D_RECT_F {
                    left: extra_card.left + 18.0 * sc,
                    top: extra_card.top + 42.0 * sc,
                    right: extra_card.right - 18.0 * sc,
                    bottom: extra_card.bottom - 14.0 * sc,
                },
                11.5 * sc,
                0,
                0,
                pal.muted,
                false,
            );
        } else {
            for (k, m) in extras.iter().take(3).enumerate() {
                let ry = extra_card.top + 42.0 * sc + (k as f32) * 34.0 * sc;
                if ry + 28.0 * sc > extra_card.bottom - 8.0 * sc {
                    break;
                }
                let active = self.is_active(&m.path);
                c.draw_text(
                    &format!("{}  ({})", m.file_name, format_size_human(m.size_bytes)),
                    D2D_RECT_F {
                        left: extra_card.left + 18.0 * sc,
                        top: ry,
                        right: extra_card.right - 110.0 * sc,
                        bottom: ry + 28.0 * sc,
                    },
                    11.5 * sc,
                    if active { 2 } else { 0 },
                    0,
                    if active { pal.accent_text } else { pal.ink },
                    false,
                );
                let btn = D2D_RECT_F {
                    left: extra_card.right - 18.0 * sc - 84.0 * sc,
                    top: ry,
                    right: extra_card.right - 18.0 * sc,
                    bottom: ry + 28.0 * sc,
                };
                let bid = 400 + k as u32;
                c.draw_pill_button(
                    btn,
                    if active { "当前使用" } else { "切换使用" },
                    None,
                    if active {
                        BtnStyle::SoftAccent
                    } else {
                        BtnStyle::Secondary
                    },
                    hover == Some(bid),
                    pressed == Some(bid),
                    active,
                    dpi,
                    &pal,
                );
                hits.push(HitBox {
                    id: bid,
                    rect: btn,
                    enabled: !active,
                });
            }
        }

        // Status + Footer
        if !self.status.is_empty() {
            c.draw_text(
                &self.status,
                D2D_RECT_F {
                    left: pad_x,
                    top: h - 70.0 * sc,
                    right: w - 130.0 * sc,
                    bottom: h - 52.0 * sc,
                },
                11.0 * sc,
                0,
                0,
                if self.status_err {
                    pal.error
                } else {
                    pal.muted
                },
                false,
            );
        }
        let close_r = D2D_RECT_F {
            left: w - pad_x - 90.0 * sc,
            top: h - 50.0 * sc,
            right: w - pad_x,
            bottom: h - 16.0 * sc,
        };
        c.draw_pill_button(
            close_r,
            "完成",
            None,
            BtnStyle::Primary,
            hover == Some(1),
            pressed == Some(1),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox {
            id: 1,
            rect: close_r,
            enabled: true,
        });
    }

    fn on_click(&mut self, hwnd: HWND, id: u32, _anchor: D2D_RECT_F, _y: f32) -> bool {
        match id {
            1 => {
                if let Some(ref job) = self.download {
                    job.cancel.store(true, Ordering::Relaxed);
                }
                true
            }
            2 => {
                let dir = user_models_dir();
                let _ = std::fs::create_dir_all(&dir);
                let _ = open_shell_target(&dir.to_string_lossy());
                false
            }
            99 => {
                if let Some(ref job) = self.download {
                    job.cancel.store(true, Ordering::Relaxed);
                }
                false
            }
            100..=199 => {
                let idx = (id - 100) as usize;
                if let Some(cat) = MODEL_CATALOG.get(idx) {
                    if let Some(local) = self.find_local(cat.file_name).cloned() {
                        self.active_path = Some(local.path.clone());
                        *self.selected_out.borrow_mut() = Some(local.path);
                        self.status = format!("已切换为 {}", local.file_name);
                        self.status_err = false;
                        return true;
                    }
                }
                false
            }
            200..=299 => {
                let idx = (id - 200) as usize;
                if let Some(cat) = MODEL_CATALOG.get(idx) {
                    if let Some(local) = self.find_local(cat.file_name).cloned() {
                        if confirm_yes_no(
                            hwnd,
                            "删除本地模型",
                            &format!(
                                "确定要永久删除 {}（{}）吗？",
                                local.file_name,
                                format_size_human(local.size_bytes)
                            ),
                        ) {
                            match std::fs::remove_file(&local.path) {
                                Ok(()) => {
                                    self.refresh();
                                    self.status = format!("已删除 {}", local.file_name);
                                    self.status_err = false;
                                }
                                Err(e) => show_error(hwnd, "删除失败", &format!("无法删除模型文件：{e}")),
                            }
                        }
                    }
                }
                false
            }
            300..=399 => {
                let idx = (id - 300) as usize;
                if idx < MODEL_CATALOG.len() {
                    self.start_download(hwnd, idx);
                }
                false
            }
            400..=499 => {
                let k = (id - 400) as usize;
                let extras: Vec<LocalModelInfo> = self
                    .local_models
                    .iter()
                    .filter(|m| m.catalog_id.is_none())
                    .cloned()
                    .collect();
                if let Some(m) = extras.get(k) {
                    self.active_path = Some(m.path.clone());
                    *self.selected_out.borrow_mut() = Some(m.path.clone());
                    return true;
                }
                false
            }
            501 => {
                self.start_ocr_download(hwnd);
                false
            }
            502 => {
                if confirm_yes_no(
                    hwnd,
                    "删除离线公式 OCR 模型",
                    &format!(
                        "确定要永久删除 PaddleOCR-VL-1.8 双文件（{}）吗？",
                        format_size_human(self.ocr_model.total_size_bytes)
                    ),
                ) {
                    match delete_local_ocr_model(&self.app_dir) {
                        Ok(()) => {
                            self.refresh();
                            self.status = "已删除离线公式 OCR 模型（PaddleOCR-VL-1.8）。".into();
                            self.status_err = false;
                        }
                        Err(e) => show_error(hwnd, "删除失败", &e),
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn on_timer(&mut self, hwnd: HWND) -> bool {
        let finished = self
            .download
            .as_ref()
            .and_then(|j| j.done.lock().unwrap().take().map(|res| (j.is_ocr_model, res)));
        if let Some((is_ocr, res)) = finished {
            unsafe {
                let _ = KillTimer(hwnd, DL_TIMER_ID);
            }
            self.download = None;
            match res {
                Ok(path) => {
                    self.refresh();
                    self.status = if is_ocr {
                        "下载完成：PaddleOCR-VL-1.8 已就绪，可在「设置 → 记录与资源 → 截屏 OCR 引擎」选择「公式 OCR (VL)」。".into()
                    } else {
                        format!(
                            "下载完成：{}，可点击「切换使用」立即加载。",
                            path.file_name().unwrap_or_default().to_string_lossy()
                        )
                    };
                    self.status_err = false;
                }
                Err(e) => {
                    self.status = e;
                    self.status_err = true;
                }
            }
            repaint_hwnd(hwnd);
            return true;
        }
        self.download.is_some()
    }
}

pub fn open_model_manager_dialog(
    owner: HWND,
    app_dir: &Path,
    active_model_path: Option<&Path>,
    palette: Palette,
) -> Option<PathBuf> {
    let selected = Rc::new(RefCell::new(None));
    let out = Rc::clone(&selected);
    let dir = app_dir.to_path_buf();
    let active = active_model_path.map(PathBuf::from);

    run_fluent_dialog(owner, "本地模型管理", 680, 646, palette, move |_hwnd, _dpi, _font| {
        let mut model = ModelManagerModel {
            app_dir: dir.clone(),
            active_path: active,
            local_models: Vec::new(),
            ocr_model: inspect_local_ocr_model(&dir),
            selected_out: out,
            download: None,
            status: String::new(),
            status_err: false,
        };
        model.refresh();
        Box::new(model)
    });
    let val = selected.borrow().clone();
    val
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_model_manager_cancels_active_download() {
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let _model = ModelManagerModel {
                app_dir: PathBuf::new(),
                active_path: None,
                local_models: Vec::new(),
                ocr_model: LocalOcrModelStatus {
                    installed: false,
                    model_path: PathBuf::new(),
                    mmproj_path: PathBuf::new(),
                    total_size_bytes: 0,
                },
                selected_out: Rc::new(RefCell::new(None)),
                download: Some(DownloadJob {
                    catalog_id: "hy-mt2-1.8b",
                    is_ocr_model: false,
                    downloaded: Arc::new(AtomicU64::new(0)),
                    total: Arc::new(AtomicU64::new(1024)),
                    cancel: Arc::clone(&cancel),
                    done: Arc::new(Mutex::new(None)),
                }),
                status: String::new(),
                status_err: false,
            };
            assert!(!cancel.load(Ordering::Relaxed));
        }
        assert!(
            cancel.load(Ordering::Relaxed),
            "Dropping ModelManagerModel (Esc/WM_CLOSE) must cancel in-flight download"
        );
    }
}

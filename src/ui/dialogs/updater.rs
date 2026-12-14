//! Fluent Mica In-App Online Updater Dialog (`发现新版本`) & Custom Mirror Dialog.
//!
//! Renders Markdown-cleaned GitHub Release notes inside a styled `RichEditBox` with
//! Fluent overlay scrollbar, real-time WinHTTP download progress & speed, SHA-256
//! integrity verification, dual-mode selection (2-second `.exe` hot-swap vs silent
//! Inno Setup installer), and cancellation safety.

use super::host::{
    create_fluent_edit, draw_input_shell, get_win_text, rect_contains, repaint_hwnd,
    run_fluent_dialog, show_dropdown_menu, FluentDialogModel,
};
use crate::core::config::load_preferences;
use crate::core::model_manager::format_size_human;
use crate::core::updater::{
    apply_hot_swap_exe, download_update_asset, validate_update_mirror, DownloadProgress,
    DownloadedUpdate, ReleaseInfo, UpdateAsset, UpdateAssetKind,
};
use crate::core::word_card::render_markdown_rich;
use crate::platform::theme::scale_px;
use crate::platform::winhttp::{HttpClient, ProxyMode};
use crate::ui::d2d::{BtnStyle, Canvas, HitBox};
use crate::ui::palette::Palette;
use crate::ui::richedit::RichEditBox;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, KillTimer, MoveWindow, PostQuitMessage, SendMessageW, SetTimer, WM_SETFONT,
};

const UPDATE_TIMER_ID: usize = 95;

const HIT_UPDATE_NOW: u32 = 1;
const HIT_LATER_OR_CANCEL: u32 = 2;
const HIT_SKIP_VERSION: u32 = 3;
const HIT_OPEN_BROWSER: u32 = 4;
const HIT_MODE_PICKER: u32 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateDialogOutcome {
    LaunchHotSwap(PathBuf),
    LaunchInstaller(PathBuf),
    SkippedVersion(String),
    OpenedBrowser,
    Later,
}

enum DownloadEvent {
    Progress(DownloadProgress),
    Done(DownloadedUpdate),
    Error(String),
}

enum DownloadPhase {
    Idle,
    Downloading {
        asset_name: String,
        progress: DownloadProgress,
        cancel: Arc<AtomicBool>,
        rx: Receiver<DownloadEvent>,
    },
    Error(String),
}

struct UpdateDialogModel {
    current_version: String,
    info: ReleaseInfo,
    mirror: String,
    can_hot_swap: bool,
    selected_kind: Option<UpdateAssetKind>,
    notes_view: RichEditBox,
    scroll_track: Option<D2D_RECT_F>,
    phase: DownloadPhase,
    anim_tick: u32,
    out: Rc<RefCell<UpdateDialogOutcome>>,
}

impl Drop for UpdateDialogModel {
    fn drop(&mut self) {
        if let DownloadPhase::Downloading { ref cancel, .. } = self.phase {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

impl UpdateDialogModel {
    fn active_asset(&self) -> Option<UpdateAsset> {
        match self.selected_kind {
            Some(UpdateAssetKind::HotSwapExe) => {
                self.info.hot_swap_asset().or_else(|| self.info.installer_asset())
            }
            Some(UpdateAssetKind::InstallerExe) => {
                self.info.installer_asset().or_else(|| self.info.hot_swap_asset())
            }
            None => self.info.preferred_asset(self.can_hot_swap),
        }
    }

    fn has_both_modes(&self) -> bool {
        self.info.hot_swap_asset().is_some() && self.info.installer_asset().is_some()
    }

    fn is_downloading(&self) -> bool {
        matches!(self.phase, DownloadPhase::Downloading { .. })
    }

    fn layout_children(&self, hwnd: HWND, dpi: u32) {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;
        self.notes_view.set_bounds(
            px(42),
            px(124),
            (cw - px(84)).max(120),
            (ch - px(270)).max(80),
        );
    }

    fn start_download(&mut self, hwnd: HWND) {
        if self.is_downloading() {
            return;
        }
        let Some(asset) = self.active_asset() else {
            *self.out.borrow_mut() = UpdateDialogOutcome::OpenedBrowser;
            unsafe {
                PostQuitMessage(0);
            }
            return;
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel::<DownloadEvent>();
        let checksums_url = self.info.checksums_url.clone();
        let mirror = self.mirror.clone();
        let asset_name = asset.name.clone();
        let total_hint = asset.size_bytes;

        let proxy_mode = ProxyMode::from_pref(&load_preferences(None).proxy_mode);
        std::thread::spawn(move || {
            let client = match HttpClient::new_with_proxy(proxy_mode) {
                Ok(c) => c,
                Err(e) => {
                    let _ = tx.send(DownloadEvent::Error(e));
                    return;
                }
            };
            let dest_dir = std::env::temp_dir().join("Bluefeather-Updates");
            let tx_prog = tx.clone();
            let res = download_update_asset(
                &asset,
                checksums_url.as_deref(),
                &mirror,
                &dest_dir,
                &cancel_bg,
                &client,
                |p| {
                    let _ = tx_prog.send(DownloadEvent::Progress(p));
                },
            );
            match res {
                Ok(done) => {
                    let _ = tx.send(DownloadEvent::Done(done));
                }
                Err(e) => {
                    let _ = tx.send(DownloadEvent::Error(e));
                }
            }
        });

        self.phase = DownloadPhase::Downloading {
            asset_name,
            progress: DownloadProgress {
                downloaded: 0,
                total: total_hint,
                bytes_per_sec: 0,
            },
            cancel,
            rx,
        };
        self.anim_tick = 0;
        unsafe {
            let _ = SetTimer(hwnd, UPDATE_TIMER_ID, 60, None);
        }
    }

    fn cancel_download(&mut self, hwnd: HWND) {
        if let DownloadPhase::Downloading { ref cancel, .. } = self.phase {
            cancel.store(true, Ordering::Relaxed);
        }
        unsafe {
            let _ = KillTimer(hwnd, UPDATE_TIMER_ID);
        }
        self.phase = DownloadPhase::Idle;
    }

    fn finish_downloaded(&mut self, hwnd: HWND, downloaded: DownloadedUpdate) {
        unsafe {
            let _ = KillTimer(hwnd, UPDATE_TIMER_ID);
        }
        match downloaded.kind {
            UpdateAssetKind::HotSwapExe => {
                let current_exe = match std::env::current_exe() {
                    Ok(p) => p,
                    Err(e) => {
                        self.phase =
                            DownloadPhase::Error(format!("无法定位当前程序路径：{e}"));
                        return;
                    }
                };
                match apply_hot_swap_exe(&current_exe, &downloaded.path) {
                    Ok(_backup) => {
                        let _ = std::fs::remove_file(&downloaded.path);
                        *self.out.borrow_mut() = UpdateDialogOutcome::LaunchHotSwap(current_exe);
                        unsafe {
                            PostQuitMessage(0);
                        }
                    }
                    Err(e) => {
                        if self.info.installer_asset().is_some() {
                            self.selected_kind = Some(UpdateAssetKind::InstallerExe);
                            self.phase = DownloadPhase::Error(format!(
                                "{e} 已自动切换为完整安装包，点击「重试更新」即可覆盖升级。"
                            ));
                        } else {
                            self.phase = DownloadPhase::Error(e);
                        }
                    }
                }
            }
            UpdateAssetKind::InstallerExe => {
                *self.out.borrow_mut() = UpdateDialogOutcome::LaunchInstaller(downloaded.path);
                unsafe {
                    PostQuitMessage(0);
                }
            }
        }
    }

    fn mirror_short_label(&self) -> String {
        short_mirror_label(&self.mirror)
    }

    fn mode_pill_label(&self) -> String {
        let Some(asset) = self.active_asset() else {
            return "仅网页发布".into();
        };
        let short = match asset.kind {
            UpdateAssetKind::HotSwapExe => "极速更新",
            UpdateAssetKind::InstallerExe => "完整安装包",
        };
        let size_part = asset
            .size_bytes
            .filter(|&s| s > 0)
            .map(|s| format!(" {}", format_size_human(s)))
            .unwrap_or_default();
        if self.has_both_modes() {
            format!("{short}{size_part} ▾")
        } else {
            format!("{short}{size_part}")
        }
    }
}

pub fn short_mirror_label(mirror: &str) -> String {
    let trimmed = mirror.trim();
    if trimmed.is_empty() {
        return "直连 GitHub".into();
    }
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let host = without_scheme
        .split('/')
        .next()
        .unwrap_or(without_scheme)
        .trim();
    if host.is_empty() {
        "自定义镜像".into()
    } else {
        host.to_string()
    }
}

fn format_speed(bps: u64) -> String {
    if bps == 0 {
        return String::new();
    }
    if bps >= 1024 * 1024 {
        format!("{:.1} MB/s", bps as f64 / (1024.0 * 1024.0))
    } else if bps >= 1024 {
        format!("{:.0} KB/s", bps as f64 / 1024.0)
    } else {
        format!("{bps} B/s")
    }
}

impl FluentDialogModel for UpdateDialogModel {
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
        let downloading = self.is_downloading();
        let pad_x = 24.0 * sc;
        let hairline_rgb = if pal.dark { 0xFFFFFF } else { 0x000000 };
        let hairline_alpha = if pal.dark { 0.075 } else { 0.065 };

        // 1. Header: Brand tile + Version title + Mode pill
        let badge_r = D2D_RECT_F {
            left: pad_x,
            top: 18.0 * sc,
            right: pad_x + 40.0 * sc,
            bottom: 58.0 * sc,
        };
        c.draw_brand_logo(badge_r);

        let mode_w = 158.0 * sc;
        let mode_r = D2D_RECT_F {
            left: w - pad_x - mode_w,
            top: 23.0 * sc,
            right: w - pad_x,
            bottom: 51.0 * sc,
        };
        let title_right = mode_r.left - 12.0 * sc;

        c.draw_text(
            &format!("发现新版本 v{}", self.info.version),
            D2D_RECT_F {
                left: 78.0 * sc,
                top: 16.0 * sc,
                right: title_right,
                bottom: 40.0 * sc,
            },
            16.0 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        c.draw_text(
            &format!(
                "当前 v{}  →  新版 v{} · {}",
                self.current_version,
                self.info.version,
                self.mirror_short_label()
            ),
            D2D_RECT_F {
                left: 78.0 * sc,
                top: 41.0 * sc,
                right: title_right,
                bottom: 59.0 * sc,
            },
            11.5 * sc,
            0,
            0,
            pal.muted,
            false,
        );

        let mode_label = self.mode_pill_label();
        let mode_clickable = self.has_both_modes() && !downloading;
        c.draw_pill_button(
            mode_r,
            &mode_label,
            None,
            if self.active_asset().is_some() {
                BtnStyle::SoftAccent
            } else {
                BtnStyle::Secondary
            },
            mode_clickable && hover == Some(HIT_MODE_PICKER),
            mode_clickable && pressed == Some(HIT_MODE_PICKER),
            downloading,
            dpi,
            &pal,
        );
        if mode_clickable {
            hits.push(HitBox {
                id: HIT_MODE_PICKER,
                rect: mode_r,
                enabled: true,
            });
        }

        // 2. Release Notes Card + Embedded RichEdit + Overlay Scrollbar
        let card = D2D_RECT_F {
            left: pad_x,
            top: 74.0 * sc,
            right: w - pad_x,
            bottom: h - 134.0 * sc,
        };
        c.draw_card(card, 12.0 * sc, pal.card, pal.border, pal.dark);
        c.draw_text(
            "更新日志",
            D2D_RECT_F {
                left: card.left + 18.0 * sc,
                top: card.top + 9.0 * sc,
                right: card.left + 146.0 * sc,
                bottom: card.top + 31.0 * sc,
            },
            11.5 * sc,
            1,
            0,
            pal.muted,
            false,
        );
        c.draw_text(
            &self.info.tag,
            D2D_RECT_F {
                left: card.right - 124.0 * sc,
                top: card.top + 9.0 * sc,
                right: card.right - 18.0 * sc,
                bottom: card.top + 31.0 * sc,
            },
            11.0 * sc,
            0,
            2,
            pal.muted,
            false,
        );
        c.draw_line(
            card.left + 16.0 * sc,
            card.top + 38.0 * sc,
            card.right - 16.0 * sc,
            card.top + 38.0 * sc,
            hairline_rgb,
            hairline_alpha,
            1.0,
        );

        if let Some(ss) = self.notes_view.scroll_state() {
            let tr = D2D_RECT_F {
                left: card.right - 12.0 * sc,
                top: card.top + 46.0 * sc,
                right: card.right - 3.0 * sc,
                bottom: card.bottom - 12.0 * sc,
            };
            self.scroll_track = Some(tr);
            c.draw_fluent_scrollbar(tr, ss.ratio_top, ss.ratio_size, false, false, sc, &pal);
        } else {
            self.scroll_track = None;
        }

        // 3. Status / Progress Strip
        let strip = D2D_RECT_F {
            left: pad_x,
            top: h - 122.0 * sc,
            right: w - pad_x,
            bottom: h - 62.0 * sc,
        };
        let strip_border = match self.phase {
            DownloadPhase::Error(_) => pal.error,
            DownloadPhase::Downloading { .. } => pal.border_accent,
            DownloadPhase::Idle => pal.border,
        };
        c.fill_round_rect(strip, 10.0 * sc, pal.subtle, 1.0);
        c.stroke_round_rect(strip, 10.0 * sc, strip_border, 1.0, 1.0);

        match &self.phase {
            DownloadPhase::Idle => {
                let (line1, line2) = match self.active_asset() {
                    Some(asset) => match asset.kind {
                        UpdateAssetKind::HotSwapExe => (
                            "更新方式：极速增量更新 · 仅替换主程序，约 2 秒自动重启".to_string(),
                            "下载完成后自动校验 SHA-256 与 PE 格式，失败时自动回滚至原程序。"
                                .to_string(),
                        ),
                        UpdateAssetKind::InstallerExe => (
                            "更新方式：完整安装包静默覆盖升级".to_string(),
                            if !self.can_hot_swap && self.info.hot_swap_asset().is_some() {
                                "当前安装目录需要管理员权限，已自动选择静默安装包（保留全部数据）。"
                                    .to_string()
                            } else {
                                "静默覆盖安装并自动重启，完整保留所有配置、历史记录与生词本。"
                                    .to_string()
                            },
                        ),
                    },
                    None => (
                        "当前 Release 未包含可直接下载的 Windows 安装包。".to_string(),
                        "点击「前往下载」将在默认浏览器中打开 GitHub Release 页面。".to_string(),
                    ),
                };
                c.draw_text(
                    &line1,
                    D2D_RECT_F {
                        left: strip.left + 14.0 * sc,
                        top: strip.top + 8.0 * sc,
                        right: strip.right - 14.0 * sc,
                        bottom: strip.top + 28.0 * sc,
                    },
                    12.0 * sc,
                    1,
                    0,
                    pal.ink,
                    false,
                );
                c.draw_text(
                    &line2,
                    D2D_RECT_F {
                        left: strip.left + 14.0 * sc,
                        top: strip.top + 30.0 * sc,
                        right: strip.right - 14.0 * sc,
                        bottom: strip.bottom - 6.0 * sc,
                    },
                    11.0 * sc,
                    0,
                    0,
                    pal.muted,
                    false,
                );
            }
            DownloadPhase::Downloading {
                asset_name,
                progress,
                ..
            } => {
                let speed_s = format_speed(progress.bytes_per_sec);
                let right_text = match progress.total.filter(|&t| t > 0) {
                    Some(tot) => {
                        let pct = ((progress.downloaded as f64 / tot as f64) * 100.0)
                            .clamp(0.0, 100.0);
                        if speed_s.is_empty() {
                            format!(
                                "{} / {} ({:.0}%)",
                                format_size_human(progress.downloaded),
                                format_size_human(tot),
                                pct
                            )
                        } else {
                            format!(
                                "{} / {} ({:.0}%) · {}",
                                format_size_human(progress.downloaded),
                                format_size_human(tot),
                                pct,
                                speed_s
                            )
                        }
                    }
                    None => {
                        if speed_s.is_empty() {
                            format!("已下载 {}", format_size_human(progress.downloaded))
                        } else {
                            format!(
                                "已下载 {} · {}",
                                format_size_human(progress.downloaded),
                                speed_s
                            )
                        }
                    }
                };
                c.draw_text(
                    &format!("正在下载 {asset_name}…"),
                    D2D_RECT_F {
                        left: strip.left + 14.0 * sc,
                        top: strip.top + 8.0 * sc,
                        right: strip.right - 220.0 * sc,
                        bottom: strip.top + 28.0 * sc,
                    },
                    11.5 * sc,
                    1,
                    0,
                    pal.ink,
                    false,
                );
                c.draw_text(
                    &right_text,
                    D2D_RECT_F {
                        left: strip.right - 220.0 * sc,
                        top: strip.top + 8.0 * sc,
                        right: strip.right - 14.0 * sc,
                        bottom: strip.top + 28.0 * sc,
                    },
                    11.0 * sc,
                    1,
                    2,
                    pal.accent_text,
                    false,
                );

                let bar = D2D_RECT_F {
                    left: strip.left + 14.0 * sc,
                    top: strip.top + 35.0 * sc,
                    right: strip.right - 14.0 * sc,
                    bottom: strip.top + 44.0 * sc,
                };
                c.fill_round_rect(bar, 4.5 * sc, pal.card, 1.0);
                c.stroke_round_rect(bar, 4.5 * sc, pal.border, 0.8, 0.8);
                let bw = (bar.right - bar.left).max(1.0);
                if let Some(tot) = progress.total.filter(|&t| t > 0) {
                    let frac = (progress.downloaded as f32 / tot as f32).clamp(0.0, 1.0);
                    if frac > 0.005 {
                        let fill = D2D_RECT_F {
                            left: bar.left,
                            top: bar.top,
                            right: (bar.left + bw * frac).max(bar.left + 9.0 * sc).min(bar.right),
                            bottom: bar.bottom,
                        };
                        c.fill_round_rect(fill, 4.5 * sc, pal.accent, 1.0);
                    }
                } else {
                    // Indeterminate smooth sweep capsule
                    let seg_w = bw * 0.28;
                    let phase = ((self.anim_tick % 40) as f32) / 40.0;
                    let x0 = bar.left + (bw - seg_w) * phase;
                    let fill = D2D_RECT_F {
                        left: x0,
                        top: bar.top,
                        right: (x0 + seg_w).min(bar.right),
                        bottom: bar.bottom,
                    };
                    c.fill_round_rect(fill, 4.5 * sc, pal.accent, 1.0);
                }
            }
            DownloadPhase::Error(msg) => {
                c.draw_text(
                    msg,
                    D2D_RECT_F {
                        left: strip.left + 14.0 * sc,
                        top: strip.top + 7.0 * sc,
                        right: strip.right - 14.0 * sc,
                        bottom: strip.bottom - 6.0 * sc,
                    },
                    11.5 * sc,
                    0,
                    0,
                    pal.error,
                    true,
                );
            }
        }

        // 4. Footer Buttons
        let by = h - 50.0 * sc;
        let bh = 34.0 * sc;

        let skip_r = D2D_RECT_F {
            left: pad_x,
            top: by,
            right: pad_x + 90.0 * sc,
            bottom: by + bh,
        };
        let browser_r = D2D_RECT_F {
            left: skip_r.right + 10.0 * sc,
            top: by,
            right: skip_r.right + 10.0 * sc + 96.0 * sc,
            bottom: by + bh,
        };

        let primary_w = 108.0 * sc;
        let primary_r = D2D_RECT_F {
            left: w - pad_x - primary_w,
            top: by,
            right: w - pad_x,
            bottom: by + bh,
        };
        let secondary_r = D2D_RECT_F {
            left: primary_r.left - 10.0 * sc - 90.0 * sc,
            top: by,
            right: primary_r.left - 10.0 * sc,
            bottom: by + bh,
        };

        c.draw_pill_button(
            skip_r,
            "跳过此版本",
            None,
            BtnStyle::Borderless,
            !downloading && hover == Some(HIT_SKIP_VERSION),
            !downloading && pressed == Some(HIT_SKIP_VERSION),
            downloading,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            browser_r,
            "浏览器打开",
            None,
            BtnStyle::Secondary,
            hover == Some(HIT_OPEN_BROWSER),
            pressed == Some(HIT_OPEN_BROWSER),
            false,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            secondary_r,
            if downloading { "取消下载" } else { "稍后提醒" },
            None,
            BtnStyle::Secondary,
            hover == Some(HIT_LATER_OR_CANCEL),
            pressed == Some(HIT_LATER_OR_CANCEL),
            false,
            dpi,
            &pal,
        );

        let primary_label = if downloading {
            "下载中…"
        } else if self.active_asset().is_none() {
            "前往下载"
        } else if matches!(self.phase, DownloadPhase::Error(_)) {
            "重试更新"
        } else {
            "立即更新"
        };
        c.draw_pill_button(
            primary_r,
            primary_label,
            None,
            BtnStyle::Primary,
            !downloading && hover == Some(HIT_UPDATE_NOW),
            !downloading && pressed == Some(HIT_UPDATE_NOW),
            downloading,
            dpi,
            &pal,
        );

        if !downloading {
            hits.push(HitBox {
                id: HIT_SKIP_VERSION,
                rect: skip_r,
                enabled: true,
            });
            hits.push(HitBox {
                id: HIT_UPDATE_NOW,
                rect: primary_r,
                enabled: true,
            });
        }
        hits.push(HitBox {
            id: HIT_OPEN_BROWSER,
            rect: browser_r,
            enabled: true,
        });
        hits.push(HitBox {
            id: HIT_LATER_OR_CANCEL,
            rect: secondary_r,
            enabled: true,
        });
    }

    fn on_click(&mut self, hwnd: HWND, id: u32, anchor: D2D_RECT_F, _y: f32) -> bool {
        match id {
            HIT_UPDATE_NOW => {
                if !self.is_downloading() {
                    self.start_download(hwnd);
                }
                false
            }
            HIT_LATER_OR_CANCEL => {
                if self.is_downloading() {
                    self.cancel_download(hwnd);
                    false
                } else {
                    *self.out.borrow_mut() = UpdateDialogOutcome::Later;
                    true
                }
            }
            HIT_SKIP_VERSION => {
                if !self.is_downloading() {
                    *self.out.borrow_mut() =
                        UpdateDialogOutcome::SkippedVersion(self.info.version.clone());
                    true
                } else {
                    false
                }
            }
            HIT_OPEN_BROWSER => {
                if self.is_downloading() {
                    self.cancel_download(hwnd);
                }
                *self.out.borrow_mut() = UpdateDialogOutcome::OpenedBrowser;
                true
            }
            HIT_MODE_PICKER => {
                if self.has_both_modes() && !self.is_downloading() {
                    let cur = self
                        .active_asset()
                        .map(|a| a.kind)
                        .unwrap_or(UpdateAssetKind::HotSwapExe);
                    let hot_sz = self
                        .info
                        .hot_swap_size
                        .filter(|&s| s > 0)
                        .map(|s| format!("（{}）", format_size_human(s)))
                        .unwrap_or_default();
                    let inst_sz = self
                        .info
                        .installer_size
                        .filter(|&s| s > 0)
                        .map(|s| format!("（{}）", format_size_human(s)))
                        .unwrap_or_default();
                    let items = vec![
                        (
                            format!("极速增量更新{hot_sz} — 仅替换主程序，2 秒重启"),
                            cur == UpdateAssetKind::HotSwapExe,
                        ),
                        (
                            format!("完整安装包静默覆盖{inst_sz} — 适合权限受限目录"),
                            cur == UpdateAssetKind::InstallerExe,
                        ),
                    ];
                    if let Some(choice) = show_dropdown_menu(hwnd, anchor, &items) {
                        self.selected_kind = Some(if choice == 0 {
                            UpdateAssetKind::HotSwapExe
                        } else {
                            UpdateAssetKind::InstallerExe
                        });
                        if matches!(self.phase, DownloadPhase::Error(_)) {
                            self.phase = DownloadPhase::Idle;
                        }
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn on_wheel(&mut self, delta: i32, _x: f32, _y: f32) -> bool {
        self.notes_view.scroll_by_wheel(delta)
    }

    fn on_mouse_down(&mut self, x: f32, y: f32) -> bool {
        if let Some(tr) = self.scroll_track {
            if rect_contains(tr, x, y) {
                let frac = ((y - tr.top) / (tr.bottom - tr.top).max(1.0)).clamp(0.0, 1.0);
                self.notes_view.scroll_to_fraction(frac);
                return true;
            }
        }
        false
    }

    fn on_drag(&mut self, _x: f32, y: f32) -> bool {
        if let Some(tr) = self.scroll_track {
            let frac = ((y - tr.top) / (tr.bottom - tr.top).max(1.0)).clamp(0.0, 1.0);
            self.notes_view.scroll_to_fraction(frac);
            return true;
        }
        false
    }

    fn on_timer(&mut self, hwnd: HWND) -> bool {
        let mut finished: Option<DownloadedUpdate> = None;
        let mut failed: Option<String> = None;
        let mut changed = false;

        if let DownloadPhase::Downloading {
            ref mut progress,
            ref rx,
            ..
        } = self.phase
        {
            self.anim_tick = self.anim_tick.wrapping_add(1);
            if progress.total.is_none() {
                changed = true;
            }
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    DownloadEvent::Progress(p) => {
                        *progress = p;
                        changed = true;
                    }
                    DownloadEvent::Done(d) => {
                        finished = Some(d);
                        changed = true;
                        break;
                    }
                    DownloadEvent::Error(e) => {
                        failed = Some(e);
                        changed = true;
                        break;
                    }
                }
            }
        }

        if let Some(done) = finished {
            self.finish_downloaded(hwnd, done);
            repaint_hwnd(hwnd);
            return true;
        }
        if let Some(err) = failed {
            unsafe {
                let _ = KillTimer(hwnd, UPDATE_TIMER_ID);
            }
            self.phase = DownloadPhase::Error(err);
            return true;
        }
        changed
    }

    fn on_dpi_changed(&mut self, hwnd: HWND, dpi: u32, _font: HFONT) {
        self.layout_children(hwnd, dpi);
    }
}

/// Strip Unicode emoji & variation selectors that `Microsoft YaHei UI` in `MSFTEDIT.DLL`
/// renders as missing-glyph boxes (`□`), while preserving all CJK, Latin, punctuation & symbols.
fn sanitize_notes_for_richedit(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for line in raw.lines() {
        let mut cleaned = String::with_capacity(line.len());
        for ch in line.chars() {
            let cp = ch as u32;
            let is_emoji_or_vs = matches!(
                cp,
                0x2600..=0x27BF     // Misc symbols & Dingbats (✨, ⚡, 🛠, etc.)
                | 0xFE00..=0xFE0F   // Variation selectors
                | 0x200D            // Zero-width joiner
                | 0x1F000..=0x1FAFF // SMP Emoji blocks
            );
            if !is_emoji_or_vs {
                cleaned.push(ch);
            }
        }
        // Collapse double spaces left after stripping an inline emoji prefix (e.g. "##  全新功能" -> "## 全新功能")
        let normalized = cleaned
            .replace("#  ", "# ")
            .replace("-  ", "- ")
            .replace("*  ", "* ");
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(normalized.trim_end());
    }
    out
}

/// Open the Fluent in-app software update dialog and return the user's chosen action.
pub fn open_update_dialog(
    owner: HWND,
    current_version: &str,
    info: &ReleaseInfo,
    mirror: &str,
    can_hot_swap: bool,
    palette: Palette,
) -> UpdateDialogOutcome {
    let outcome = Rc::new(RefCell::new(UpdateDialogOutcome::Later));
    let out = Rc::clone(&outcome);
    let cur_ver = current_version.to_string();
    let rel = info.clone();
    let mirror_s = mirror.to_string();
    let title = format!("蓝羽翻译 · 发现新版本 v{}", info.version);

    run_fluent_dialog(owner, &title, 584, 524, palette, move |hwnd, dpi, _font| {
        let mut notes_view = RichEditBox::create_with_scrollbar(
            hwnd,
            21,
            true,
            palette.card,
            palette.ink,
            "",
            10,
            3,
            false,
        )
        .unwrap();
        notes_view.set_semantic_colors(palette.accent_text, palette.muted, palette.accent_text);
        notes_view.set_compact_spacing(true);
        let raw_notes = if rel.notes.trim().is_empty() {
            "本版本包含常规功能优化与问题修复。".to_string()
        } else {
            sanitize_notes_for_richedit(&rel.notes)
        };
        let rich = render_markdown_rich(&raw_notes, false);
        notes_view.set_rich_text(&rich);
        notes_view.scroll_to_top();

        let initial_kind = rel.preferred_asset(can_hot_swap).map(|a| a.kind);
        let model = UpdateDialogModel {
            current_version: cur_ver,
            info: rel,
            mirror: mirror_s,
            can_hot_swap,
            selected_kind: initial_kind,
            notes_view,
            scroll_track: None,
            phase: DownloadPhase::Idle,
            anim_tick: 0,
            out,
        };
        model.layout_children(hwnd, dpi);
        Box::new(model)
    });

    let val = outcome.borrow().clone();
    val
}

// ---------------------------------------------------------------------------
// Custom Update Mirror Input Dialog
// ---------------------------------------------------------------------------

struct CustomMirrorModel {
    edit: HWND,
    error: String,
    out: Rc<RefCell<Option<String>>>,
}

impl CustomMirrorModel {
    fn layout_children(&self, hwnd: HWND, dpi: u32, font: HFONT) {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
            let cw = rc.right - rc.left;
            SendMessageW(self.edit, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
            let _ = MoveWindow(
                self.edit,
                px(36),
                px(76),
                (cw - px(72)).max(120),
                px(20),
                true,
            );
        }
    }

    fn submit(&mut self) -> bool {
        let raw = get_win_text(self.edit);
        match validate_update_mirror(&raw) {
            Ok(normalized) => {
                *self.out.borrow_mut() = Some(normalized);
                true
            }
            Err(e) => {
                self.error = e;
                false
            }
        }
    }
}

impl FluentDialogModel for CustomMirrorModel {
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
            "自定义更新下载镜像",
            D2D_RECT_F {
                left: pad_x,
                top: 18.0 * sc,
                right: w - pad_x,
                bottom: 40.0 * sc,
            },
            15.0 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        c.draw_text(
            "输入 HTTPS 代理前缀（如 https://gh-proxy.com/），留空则直连 GitHub。",
            D2D_RECT_F {
                left: pad_x,
                top: 42.0 * sc,
                right: w - pad_x,
                bottom: 60.0 * sc,
            },
            11.5 * sc,
            0,
            0,
            pal.muted,
            false,
        );
        let inp_r = D2D_RECT_F {
            left: pad_x,
            top: 68.0 * sc,
            right: w - pad_x,
            bottom: 104.0 * sc,
        };
        draw_input_shell(c, inp_r, sc, &pal);

        if !self.error.is_empty() {
            c.draw_text(
                &self.error,
                D2D_RECT_F {
                    left: pad_x,
                    top: 112.0 * sc,
                    right: w - pad_x,
                    bottom: 150.0 * sc,
                },
                11.0 * sc,
                0,
                0,
                pal.error,
                true,
            );
        }

        let by = h - 50.0 * sc;
        let bh = 34.0 * sc;
        let ok_r = D2D_RECT_F {
            left: w - pad_x - 88.0 * sc,
            top: by,
            right: w - pad_x,
            bottom: by + bh,
        };
        let cancel_r = D2D_RECT_F {
            left: ok_r.left - 10.0 * sc - 78.0 * sc,
            top: by,
            right: ok_r.left - 10.0 * sc,
            bottom: by + bh,
        };
        c.draw_pill_button(
            cancel_r,
            "取消",
            None,
            BtnStyle::Secondary,
            hover == Some(2),
            pressed == Some(2),
            false,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            ok_r,
            "保存",
            None,
            BtnStyle::Primary,
            hover == Some(1),
            pressed == Some(1),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox {
            id: 2,
            rect: cancel_r,
            enabled: true,
        });
        hits.push(HitBox {
            id: 1,
            rect: ok_r,
            enabled: true,
        });
    }

    fn on_click(&mut self, _hwnd: HWND, id: u32, _anchor: D2D_RECT_F, _y: f32) -> bool {
        match id {
            1 => self.submit(),
            2 => true,
            _ => false,
        }
    }

    fn on_enter_key(&mut self, _hwnd: HWND) -> bool {
        self.submit()
    }

    fn on_dpi_changed(&mut self, hwnd: HWND, dpi: u32, font: HFONT) {
        self.layout_children(hwnd, dpi, font);
    }
}

/// Prompt the user for a custom HTTPS GitHub mirror prefix (or empty for direct GitHub).
pub fn open_update_mirror_dialog(
    owner: HWND,
    current_mirror: &str,
    palette: Palette,
) -> Option<String> {
    let result = Rc::new(RefCell::new(None));
    let out = Rc::clone(&result);
    let init_s = current_mirror.to_string();

    run_fluent_dialog(
        owner,
        "自定义更新镜像",
        470,
        236,
        palette,
        move |hwnd, dpi, font| {
            let px = |v| scale_px(v, dpi);
            let mut rc = RECT::default();
            unsafe {
                let _ = GetClientRect(hwnd, &mut rc);
            }
            let cw = rc.right - rc.left;
            let edit = create_fluent_edit(
                hwnd,
                &init_s,
                px(36),
                px(76),
                (cw - px(72)).max(120),
                px(20),
                22,
                font,
            );
            unsafe {
                let _ = SetFocus(edit);
            }
            Box::new(CustomMirrorModel {
                edit,
                error: String::new(),
                out,
            })
        },
    );

    let val = result.borrow().clone();
    val
}

// ---------------------------------------------------------------------------
// Dedicated Fluent Update Status Dialog (`当前已是最新版本` / `检查更新失败`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStatusKind {
    UpToDate,
    CheckFailed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateStatusAction {
    Close,
    Retry,
    OpenReleases,
}

const HIT_STATUS_OK: u32 = 1;
const HIT_STATUS_RETRY: u32 = 2;
const HIT_STATUS_RELEASES: u32 = 3;

struct UpdateStatusModel {
    kind: UpdateStatusKind,
    current_version: String,
    mirror_label: String,
    auto_check_enabled: bool,
    out: Rc<RefCell<UpdateStatusAction>>,
}

impl FluentDialogModel for UpdateStatusModel {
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
        let footer_h = 58.0 * sc;
        let fy = h - footer_h;
        let hairline_rgb = if pal.dark { 0xFFFFFF } else { 0x000000 };
        let hairline_alpha = if pal.dark { 0.075 } else { 0.065 };

        match &self.kind {
            UpdateStatusKind::UpToDate => {
                // Hero brand badge with soft ambient halo + emerald checkmark
                let cx = w * 0.5;
                let badge_sz = 50.0 * sc;
                let badge_cy = 50.0 * sc;
                c.fill_circle(cx, badge_cy, 36.0 * sc, pal.accent, if pal.dark { 0.14 } else { 0.10 });
                let badge_r = D2D_RECT_F {
                    left: cx - badge_sz * 0.5,
                    top: badge_cy - badge_sz * 0.5,
                    right: cx + badge_sz * 0.5,
                    bottom: badge_cy + badge_sz * 0.5,
                };
                c.draw_brand_logo(badge_r);
                // Crisp emerald checkmark badge at bottom-right of brand tile
                let ck_x = badge_r.right - 2.0 * sc;
                let ck_y = badge_r.bottom - 2.0 * sc;
                c.fill_circle(ck_x, ck_y, 11.5 * sc, pal.canvas, 1.0);
                c.fill_circle(ck_x, ck_y, 9.2 * sc, pal.success, 1.0);
                c.draw_line(
                    ck_x - 3.6 * sc,
                    ck_y + 0.2 * sc,
                    ck_x - 1.0 * sc,
                    ck_y + 2.8 * sc,
                    0xFFFFFF,
                    1.0,
                    2.0 * sc,
                );
                c.draw_line(
                    ck_x - 1.0 * sc,
                    ck_y + 2.8 * sc,
                    ck_x + 4.0 * sc,
                    ck_y - 2.6 * sc,
                    0xFFFFFF,
                    1.0,
                    2.0 * sc,
                );

                // Clean headline (no redundant caption repeat)
                c.draw_text(
                    "当前已是最新版本",
                    D2D_RECT_F {
                        left: 24.0 * sc,
                        top: 90.0 * sc,
                        right: w - 24.0 * sc,
                        bottom: 118.0 * sc,
                    },
                    16.5 * sc,
                    2,
                    1,
                    pal.ink,
                    false,
                );

                // Version + update source metadata pill
                let meta = format!(
                    "蓝羽翻译 v{}  ·  {}",
                    self.current_version, self.mirror_label
                );
                let pill_w = ((meta.chars().count() as f32) * 8.4 + 34.0)
                    .clamp(190.0, 340.0)
                    * sc;
                let pill_r = D2D_RECT_F {
                    left: cx - pill_w * 0.5,
                    top: 126.0 * sc,
                    right: cx + pill_w * 0.5,
                    bottom: 152.0 * sc,
                };
                c.fill_round_rect(pill_r, 13.0 * sc, pal.card, 1.0);
                c.stroke_round_rect(pill_r, 13.0 * sc, pal.border, 1.0, 1.0);
                c.draw_text(
                    &meta,
                    pill_r,
                    11.5 * sc,
                    1,
                    1,
                    pal.accent_text,
                    false,
                );

                // Subtle reassurance line (always given clear vertical room above footer at 100%-200% DPI)
                let sub = if self.auto_check_enabled {
                    "已开启后台自动检测，有新版本发布时将在顶栏温馨提醒。"
                } else {
                    "当前为最新稳定版；开启自动检测可第一时间获取后续更新。"
                };
                if fy - 166.0 * sc >= 20.0 * sc {
                    c.draw_text(
                        sub,
                        D2D_RECT_F {
                            left: 24.0 * sc,
                            top: 164.0 * sc,
                            right: w - 24.0 * sc,
                            bottom: fy - 12.0 * sc,
                        },
                        11.5 * sc,
                        0,
                        1,
                        pal.muted,
                        true,
                    );
                }
            }
            UpdateStatusKind::CheckFailed(err_msg) => {
                let cx = w * 0.5;
                let icon_cy = 44.0 * sc;
                let err_soft = if pal.dark { 0x3A1E26 } else { 0xFEE2E2 };
                c.fill_circle(cx, icon_cy, 30.0 * sc, pal.error, if pal.dark { 0.14 } else { 0.09 });
                c.fill_circle(cx, icon_cy, 21.0 * sc, err_soft, 1.0);
                c.stroke_round_rect(
                    D2D_RECT_F {
                        left: cx - 21.0 * sc,
                        top: icon_cy - 21.0 * sc,
                        right: cx + 21.0 * sc,
                        bottom: icon_cy + 21.0 * sc,
                    },
                    21.0 * sc,
                    pal.error,
                    0.55,
                    1.2 * sc,
                );
                // Vector exclamation mark `!`
                c.draw_line(
                    cx,
                    icon_cy - 9.0 * sc,
                    cx,
                    icon_cy + 2.0 * sc,
                    pal.error,
                    1.0,
                    2.6 * sc,
                );
                c.fill_circle(cx, icon_cy + 8.0 * sc, 1.8 * sc, pal.error, 1.0);

                c.draw_text(
                    "检查更新失败",
                    D2D_RECT_F {
                        left: 24.0 * sc,
                        top: 78.0 * sc,
                        right: w - 24.0 * sc,
                        bottom: 104.0 * sc,
                    },
                    16.0 * sc,
                    2,
                    1,
                    pal.ink,
                    false,
                );

                // Clean detail panel for exact error reason
                let detail = D2D_RECT_F {
                    left: 24.0 * sc,
                    top: 112.0 * sc,
                    right: w - 24.0 * sc,
                    bottom: fy - 42.0 * sc,
                };
                c.fill_round_rect(detail, 12.0 * sc, pal.card, 1.0);
                c.stroke_round_rect(detail, 12.0 * sc, pal.border, 1.0, 1.0);
                c.draw_text(
                    err_msg,
                    D2D_RECT_F {
                        left: detail.left + 16.0 * sc,
                        top: detail.top + 12.0 * sc,
                        right: detail.right - 16.0 * sc,
                        bottom: detail.bottom - 12.0 * sc,
                    },
                    12.0 * sc,
                    0,
                    0,
                    pal.ink,
                    true,
                );

                c.draw_text(
                    "提示：网络波动时可在「关于 → 更新下载源」切换加速镜像或稍后重试。",
                    D2D_RECT_F {
                        left: 24.0 * sc,
                        top: fy - 34.0 * sc,
                        right: w - 24.0 * sc,
                        bottom: fy - 10.0 * sc,
                    },
                    11.0 * sc,
                    0,
                    1,
                    pal.muted,
                    false,
                );
            }
        }

        // Win11 Fluent ContentDialog footer strip
        c.fill_rect(
            D2D_RECT_F {
                left: 0.0,
                top: fy,
                right: w,
                bottom: h,
            },
            pal.header,
            1.0,
        );
        c.draw_line(0.0, fy, w, fy, hairline_rgb, hairline_alpha, 1.0);

        let bh = 34.0 * sc;
        let by = fy + (footer_h - bh) * 0.5;
        let rel_r = D2D_RECT_F {
            left: 24.0 * sc,
            top: by,
            right: 24.0 * sc + 104.0 * sc,
            bottom: by + bh,
        };
        c.draw_pill_button(
            rel_r,
            "查看发布页",
            None,
            BtnStyle::Secondary,
            hover == Some(HIT_STATUS_RELEASES),
            pressed == Some(HIT_STATUS_RELEASES),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox {
            id: HIT_STATUS_RELEASES,
            rect: rel_r,
            enabled: true,
        });

        match self.kind {
            UpdateStatusKind::UpToDate => {
                let ok_r = D2D_RECT_F {
                    left: w - 24.0 * sc - 90.0 * sc,
                    top: by,
                    right: w - 24.0 * sc,
                    bottom: by + bh,
                };
                c.draw_pill_button(
                    ok_r,
                    "好的",
                    None,
                    BtnStyle::Primary,
                    hover == Some(HIT_STATUS_OK),
                    pressed == Some(HIT_STATUS_OK),
                    false,
                    dpi,
                    &pal,
                );
                hits.push(HitBox {
                    id: HIT_STATUS_OK,
                    rect: ok_r,
                    enabled: true,
                });
            }
            UpdateStatusKind::CheckFailed(_) => {
                let ok_r = D2D_RECT_F {
                    left: w - 24.0 * sc - 80.0 * sc,
                    top: by,
                    right: w - 24.0 * sc,
                    bottom: by + bh,
                };
                let retry_r = D2D_RECT_F {
                    left: ok_r.left - 10.0 * sc - 90.0 * sc,
                    top: by,
                    right: ok_r.left - 10.0 * sc,
                    bottom: by + bh,
                };
                c.draw_pill_button(
                    retry_r,
                    "重新检查",
                    None,
                    BtnStyle::SoftAccent,
                    hover == Some(HIT_STATUS_RETRY),
                    pressed == Some(HIT_STATUS_RETRY),
                    false,
                    dpi,
                    &pal,
                );
                c.draw_pill_button(
                    ok_r,
                    "关闭",
                    None,
                    BtnStyle::Primary,
                    hover == Some(HIT_STATUS_OK),
                    pressed == Some(HIT_STATUS_OK),
                    false,
                    dpi,
                    &pal,
                );
                hits.push(HitBox {
                    id: HIT_STATUS_RETRY,
                    rect: retry_r,
                    enabled: true,
                });
                hits.push(HitBox {
                    id: HIT_STATUS_OK,
                    rect: ok_r,
                    enabled: true,
                });
            }
        }
    }

    fn on_click(&mut self, _hwnd: HWND, id: u32, _anchor: D2D_RECT_F, _y: f32) -> bool {
        match id {
            HIT_STATUS_OK => {
                *self.out.borrow_mut() = UpdateStatusAction::Close;
                true
            }
            HIT_STATUS_RETRY => {
                *self.out.borrow_mut() = UpdateStatusAction::Retry;
                true
            }
            HIT_STATUS_RELEASES => {
                *self.out.borrow_mut() = UpdateStatusAction::OpenReleases;
                true
            }
            _ => false,
        }
    }

    fn on_enter_key(&mut self, _hwnd: HWND) -> bool {
        *self.out.borrow_mut() = UpdateStatusAction::Close;
        true
    }
}

/// Show a dedicated, branded Fluent dialog for "already up to date" or "update check failed".
pub fn open_update_status_dialog(
    owner: HWND,
    kind: UpdateStatusKind,
    current_version: &str,
    mirror: &str,
    auto_check_enabled: bool,
    palette: Palette,
) -> UpdateStatusAction {
    let result = Rc::new(RefCell::new(UpdateStatusAction::Close));
    let out = Rc::clone(&result);
    let (logical_w, logical_h) = match &kind {
        // Account for Win32 non-client caption + modal frame (~40-44px at 100% DPI) so the
        // body subtitle & hint lines always have generous breathing room above the footer.
        UpdateStatusKind::UpToDate => (436, 310),
        UpdateStatusKind::CheckFailed(_) => (460, 336),
    };
    let ver = current_version.to_string();
    let mirror_lbl = short_mirror_label(mirror);

    run_fluent_dialog(
        owner,
        "蓝羽翻译 · 检查更新",
        logical_w,
        logical_h,
        palette,
        move |_hwnd, _dpi, _font| {
            Box::new(UpdateStatusModel {
                kind,
                current_version: ver,
                mirror_label: mirror_lbl,
                auto_check_enabled,
                out,
            })
        },
    );

    let act = *result.borrow();
    act
}

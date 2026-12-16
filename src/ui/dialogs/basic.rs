//! Basic Fluent Direct2D modal dialogs: Profile Name, Prompt Template, and Source Editor
//! (all supporting scrollbar drag & `WM_DPICHANGED` live rescaling).

use super::host::{
    create_fluent_edit, draw_input_shell, get_win_text, rect_contains, run_fluent_dialog,
    FluentDialogModel,
};
use crate::core::document::merge_soft_lines;
use crate::core::prompt::{validate_prompt_template, DEFAULT_PROMPT_TEMPLATE};
use crate::platform::theme::scale_px;
use crate::ui::d2d::{BtnStyle, Canvas, HitBox, IconKind};
use crate::ui::palette::Palette;
use crate::ui::richedit::RichEditBox;
use std::cell::RefCell;
use std::rc::Rc;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, MoveWindow, SendMessageW, WM_SETFONT};

// ---------------------------------------------------------------------------
// 1. Profile Name Dialog
// ---------------------------------------------------------------------------

struct ProfileNameModel {
    title: String,
    edit: HWND,
    error: String,
    out: Rc<RefCell<Option<String>>>,
}

impl ProfileNameModel {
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
                px(58),
                (cw - px(72)).max(120),
                px(20),
                true,
            );
        }
    }

    fn submit(&mut self) -> bool {
        let val = get_win_text(self.edit);
        match crate::core::config::validate_profile_name(&val) {
            Ok(valid) => {
                *self.out.borrow_mut() = Some(valid);
                true
            }
            Err(e) => {
                self.error = e;
                false
            }
        }
    }
}

impl FluentDialogModel for ProfileNameModel {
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
        c.draw_text(
            &self.title,
            D2D_RECT_F {
                left: 24.0 * sc,
                top: 18.0 * sc,
                right: w - 24.0 * sc,
                bottom: 42.0 * sc,
            },
            15.0 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        let inp_r = D2D_RECT_F {
            left: 24.0 * sc,
            top: 50.0 * sc,
            right: w - 24.0 * sc,
            bottom: 86.0 * sc,
        };
        draw_input_shell(c, inp_r, sc, &pal);

        if !self.error.is_empty() {
            c.draw_text(
                &self.error,
                D2D_RECT_F {
                    left: 24.0 * sc,
                    top: 94.0 * sc,
                    right: w - 24.0 * sc,
                    bottom: 112.0 * sc,
                },
                11.5 * sc,
                0,
                0,
                pal.error,
                false,
            );
        }

        let by = h - 50.0 * sc;
        let bh = 34.0 * sc;
        let ok_r = D2D_RECT_F {
            left: w - 24.0 * sc - 88.0 * sc,
            top: by,
            right: w - 24.0 * sc,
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
            "确定",
            None,
            BtnStyle::Primary,
            hover == Some(1),
            pressed == Some(1),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox { id: 2, rect: cancel_r, enabled: true });
        hits.push(HitBox { id: 1, rect: ok_r, enabled: true });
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

pub fn open_profile_name_dialog(
    owner: HWND,
    title: &str,
    initial: &str,
    palette: Palette,
) -> Option<String> {
    let result = Rc::new(RefCell::new(None));
    let out = Rc::clone(&result);
    let init_s = initial.to_string();
    let heading = format!("{title}（请输入配置名称）");

    run_fluent_dialog(owner, title, 432, 214, palette, move |hwnd, dpi, font| {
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
            px(58),
            (cw - px(72)).max(120),
            px(20),
            11,
            font,
        );
        unsafe {
            let _ = SetFocus(edit);
        }
        Box::new(ProfileNameModel {
            title: heading,
            edit,
            error: String::new(),
            out,
        })
    });
    let val = result.borrow().clone();
    val
}

// ---------------------------------------------------------------------------
// 2. Prompt Template Dialog (`翻译提示词模板`)
// ---------------------------------------------------------------------------

struct PromptModel {
    editor: RichEditBox,
    scroll_track: Option<D2D_RECT_F>,
    error: String,
    out: Rc<RefCell<Option<Option<String>>>>,
}

impl PromptModel {
    fn layout_children(&self, hwnd: HWND, dpi: u32) {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;
        self.editor.set_bounds(
            px(42),
            px(122),
            (cw - px(84)).max(120),
            (ch - px(216)).max(80),
        );
    }
}

impl FluentDialogModel for PromptModel {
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
        c.draw_text(
            "自定义翻译提示词模板",
            D2D_RECT_F {
                left: 24.0 * sc,
                top: 18.0 * sc,
                right: w - 24.0 * sc,
                bottom: 42.0 * sc,
            },
            16.0 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        c.draw_text(
            "模板须包含 {text} 和 {target_language}，字面花括号请写作 {{ 和 }}。",
            D2D_RECT_F {
                left: 24.0 * sc,
                top: 44.0 * sc,
                right: w - 24.0 * sc,
                bottom: 62.0 * sc,
            },
            11.5 * sc,
            0,
            0,
            pal.muted,
            false,
        );

        let chip_y = 70.0 * sc;
        let chip_h = 26.0 * sc;
        let c1 = D2D_RECT_F {
            left: 24.0 * sc,
            top: chip_y,
            right: 24.0 * sc + 136.0 * sc,
            bottom: chip_y + chip_h,
        };
        let c2 = D2D_RECT_F {
            left: c1.right + 10.0 * sc,
            top: chip_y,
            right: c1.right + 10.0 * sc + 80.0 * sc,
            bottom: chip_y + chip_h,
        };
        c.draw_pill_button(
            c1,
            "+ {target_language}",
            None,
            BtnStyle::SoftAccent,
            hover == Some(10),
            pressed == Some(10),
            false,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            c2,
            "+ {text}",
            None,
            BtnStyle::SoftAccent,
            hover == Some(11),
            pressed == Some(11),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox { id: 10, rect: c1, enabled: true });
        hits.push(HitBox { id: 11, rect: c2, enabled: true });

        let card = D2D_RECT_F {
            left: 24.0 * sc,
            top: 108.0 * sc,
            right: w - 24.0 * sc,
            bottom: h - 80.0 * sc,
        };
        c.draw_card(card, 12.0 * sc, pal.card, pal.border, pal.dark);

        if let Some(ss) = self.editor.scroll_state() {
            let tr = D2D_RECT_F {
                left: card.right - 12.0 * sc,
                top: card.top + 12.0 * sc,
                right: card.right - 3.0 * sc,
                bottom: card.bottom - 12.0 * sc,
            };
            self.scroll_track = Some(tr);
            c.draw_fluent_scrollbar(tr, ss.ratio_top, ss.ratio_size, false, false, sc, &pal);
        } else {
            self.scroll_track = None;
        }

        if !self.error.is_empty() {
            c.draw_text(
                &self.error,
                D2D_RECT_F {
                    left: 24.0 * sc,
                    top: card.bottom + 6.0 * sc,
                    right: w - 24.0 * sc,
                    bottom: card.bottom + 24.0 * sc,
                },
                11.5 * sc,
                0,
                0,
                pal.error,
                false,
            );
        }

        let by = h - 50.0 * sc;
        let bh = 34.0 * sc;
        let reset_r = D2D_RECT_F {
            left: 24.0 * sc,
            top: by,
            right: 24.0 * sc + 120.0 * sc,
            bottom: by + bh,
        };
        let save_r = D2D_RECT_F {
            left: w - 24.0 * sc - 100.0 * sc,
            top: by,
            right: w - 24.0 * sc,
            bottom: by + bh,
        };
        let cancel_r = D2D_RECT_F {
            left: save_r.left - 10.0 * sc - 78.0 * sc,
            top: by,
            right: save_r.left - 10.0 * sc,
            bottom: by + bh,
        };
        c.draw_pill_button(
            reset_r,
            "恢复默认模板",
            Some(IconKind::Reload),
            BtnStyle::Secondary,
            hover == Some(3),
            pressed == Some(3),
            false,
            dpi,
            &pal,
        );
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
            save_r,
            "保存模板",
            None,
            BtnStyle::Primary,
            hover == Some(1),
            pressed == Some(1),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox { id: 3, rect: reset_r, enabled: true });
        hits.push(HitBox { id: 2, rect: cancel_r, enabled: true });
        hits.push(HitBox { id: 1, rect: save_r, enabled: true });
    }

    fn on_click(&mut self, _hwnd: HWND, id: u32, _anchor: D2D_RECT_F, _y: f32) -> bool {
        match id {
            10 => {
                let mut cur = self.editor.get_text();
                cur.push_str("{target_language}");
                self.editor.set_plain(&cur);
                self.error.clear();
                false
            }
            11 => {
                let mut cur = self.editor.get_text();
                cur.push_str("{text}");
                self.editor.set_plain(&cur);
                self.error.clear();
                false
            }
            3 => {
                self.editor.set_plain(DEFAULT_PROMPT_TEMPLATE);
                self.error.clear();
                false
            }
            1 => {
                let raw = self.editor.get_text();
                match validate_prompt_template(&raw) {
                    Ok(valid) => {
                        let stored = if valid == DEFAULT_PROMPT_TEMPLATE {
                            None
                        } else {
                            Some(valid)
                        };
                        *self.out.borrow_mut() = Some(stored);
                        true
                    }
                    Err(e) => {
                        self.error = e;
                        false
                    }
                }
            }
            2 => true,
            _ => false,
        }
    }

    fn on_mouse_down(&mut self, x: f32, y: f32) -> bool {
        if let Some(tr) = self.scroll_track {
            if rect_contains(tr, x, y) {
                let frac = ((y - tr.top) / (tr.bottom - tr.top).max(1.0)).clamp(0.0, 1.0);
                self.editor.scroll_to_fraction(frac);
                return true;
            }
        }
        false
    }

    fn on_drag(&mut self, _x: f32, y: f32) -> bool {
        if let Some(tr) = self.scroll_track {
            let frac = ((y - tr.top) / (tr.bottom - tr.top).max(1.0)).clamp(0.0, 1.0);
            self.editor.scroll_to_fraction(frac);
            return true;
        }
        false
    }

    fn on_dpi_changed(&mut self, hwnd: HWND, dpi: u32, _font: HFONT) {
        self.layout_children(hwnd, dpi);
    }
}

pub fn open_prompt_dialog(
    owner: HWND,
    current: Option<&str>,
    palette: Palette,
) -> Option<Option<String>> {
    let result = Rc::new(RefCell::new(None));
    let out = Rc::clone(&result);
    let init = current.unwrap_or(DEFAULT_PROMPT_TEMPLATE).to_string();

    run_fluent_dialog(owner, "翻译提示词模板", 640, 450, palette, move |hwnd, dpi, _font| {
        let mut editor = RichEditBox::create_with_scrollbar(
            hwnd,
            12,
            false,
            palette.card,
            palette.ink,
            "",
            11,
            4,
            false,
        )
        .unwrap();
        editor.set_plain(&init);
        unsafe {
            let _ = SetFocus(editor.hwnd);
        }
        let model = PromptModel {
            editor,
            scroll_track: None,
            error: String::new(),
            out,
        };
        model.layout_children(hwnd, dpi);
        Box::new(model)
    });
    let val = result.borrow().clone();
    val
}

// ---------------------------------------------------------------------------
// 3. Source Text Correction Dialog (`校正原文`)
// ---------------------------------------------------------------------------

struct SourceEditorModel {
    editor: RichEditBox,
    scroll_track: Option<D2D_RECT_F>,
    error: String,
    out: Rc<RefCell<Option<String>>>,
}

impl SourceEditorModel {
    fn layout_children(&self, hwnd: HWND, dpi: u32) {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;
        self.editor.set_bounds(
            px(42),
            px(88),
            (cw - px(84)).max(120),
            (ch - px(182)).max(100),
        );
    }
}

impl FluentDialogModel for SourceEditorModel {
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
        c.draw_text(
            "校正原文",
            D2D_RECT_F {
                left: 24.0 * sc,
                top: 18.0 * sc,
                right: w - 24.0 * sc,
                bottom: 42.0 * sc,
            },
            16.0 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        c.draw_text(
            "修改 OCR 识别或选中的文字后重新翻译，支持一键合并 PDF 软折行。",
            D2D_RECT_F {
                left: 24.0 * sc,
                top: 44.0 * sc,
                right: w - 24.0 * sc,
                bottom: 62.0 * sc,
            },
            11.5 * sc,
            0,
            0,
            pal.muted,
            false,
        );

        let card = D2D_RECT_F {
            left: 24.0 * sc,
            top: 74.0 * sc,
            right: w - 24.0 * sc,
            bottom: h - 80.0 * sc,
        };
        c.draw_card(card, 12.0 * sc, pal.card, pal.border, pal.dark);
        if let Some(ss) = self.editor.scroll_state() {
            let tr = D2D_RECT_F {
                left: card.right - 12.0 * sc,
                top: card.top + 12.0 * sc,
                right: card.right - 3.0 * sc,
                bottom: card.bottom - 12.0 * sc,
            };
            self.scroll_track = Some(tr);
            c.draw_fluent_scrollbar(tr, ss.ratio_top, ss.ratio_size, false, false, sc, &pal);
        } else {
            self.scroll_track = None;
        }

        if !self.error.is_empty() {
            c.draw_text(
                &self.error,
                D2D_RECT_F {
                    left: 24.0 * sc,
                    top: card.bottom + 6.0 * sc,
                    right: w - 24.0 * sc,
                    bottom: card.bottom + 24.0 * sc,
                },
                11.5 * sc,
                0,
                0,
                pal.error,
                false,
            );
        }

        let by = h - 50.0 * sc;
        let bh = 34.0 * sc;
        let merge_r = D2D_RECT_F {
            left: 24.0 * sc,
            top: by,
            right: 24.0 * sc + 112.0 * sc,
            bottom: by + bh,
        };
        let ok_r = D2D_RECT_F {
            left: w - 24.0 * sc - 100.0 * sc,
            top: by,
            right: w - 24.0 * sc,
            bottom: by + bh,
        };
        let cancel_r = D2D_RECT_F {
            left: ok_r.left - 10.0 * sc - 78.0 * sc,
            top: by,
            right: ok_r.left - 10.0 * sc,
            bottom: by + bh,
        };
        c.draw_pill_button(
            merge_r,
            "合并折行",
            Some(IconKind::Wand),
            BtnStyle::Secondary,
            hover == Some(3),
            pressed == Some(3),
            false,
            dpi,
            &pal,
        );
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
            "重新翻译",
            None,
            BtnStyle::Primary,
            hover == Some(1),
            pressed == Some(1),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox { id: 3, rect: merge_r, enabled: true });
        hits.push(HitBox { id: 2, rect: cancel_r, enabled: true });
        hits.push(HitBox { id: 1, rect: ok_r, enabled: true });
    }

    fn on_click(&mut self, _hwnd: HWND, id: u32, _anchor: D2D_RECT_F, _y: f32) -> bool {
        match id {
            3 => {
                let raw = self.editor.get_text();
                self.editor.set_plain(&merge_soft_lines(&raw));
                self.error.clear();
                false
            }
            1 => {
                let val = self.editor.get_text();
                if val.trim().is_empty() {
                    self.error = "请保留要翻译的原文。".into();
                    return false;
                }
                if val.chars().count() > crate::core::backend::MAX_DOCUMENT_CHARS {
                    self.error = "原文超出单次最大长度限制。".into();
                    return false;
                }
                *self.out.borrow_mut() = Some(val);
                true
            }
            2 => true,
            _ => false,
        }
    }

    fn on_mouse_down(&mut self, x: f32, y: f32) -> bool {
        if let Some(tr) = self.scroll_track {
            if rect_contains(tr, x, y) {
                let frac = ((y - tr.top) / (tr.bottom - tr.top).max(1.0)).clamp(0.0, 1.0);
                self.editor.scroll_to_fraction(frac);
                return true;
            }
        }
        false
    }

    fn on_drag(&mut self, _x: f32, y: f32) -> bool {
        if let Some(tr) = self.scroll_track {
            let frac = ((y - tr.top) / (tr.bottom - tr.top).max(1.0)).clamp(0.0, 1.0);
            self.editor.scroll_to_fraction(frac);
            return true;
        }
        false
    }

    fn on_dpi_changed(&mut self, hwnd: HWND, dpi: u32, _font: HFONT) {
        self.layout_children(hwnd, dpi);
    }
}

pub fn open_source_editor(owner: HWND, initial: &str, palette: Palette) -> Option<String> {
    let result = Rc::new(RefCell::new(None));
    let out = Rc::clone(&result);
    let init = initial.replace("\r\n", "\n");

    run_fluent_dialog(owner, "校正原文", 680, 490, palette, move |hwnd, dpi, _font| {
        let mut editor = RichEditBox::create_with_scrollbar(
            hwnd,
            12,
            false,
            palette.card,
            palette.ink,
            "",
            11,
            4,
            false,
        )
        .unwrap();
        editor.set_plain(&init);
        unsafe {
            let _ = SetFocus(editor.hwnd);
        }
        let model = SourceEditorModel {
            editor,
            scroll_track: None,
            error: String::new(),
            out,
        };
        model.layout_children(hwnd, dpi);
        Box::new(model)
    });
    let val = result.borrow().clone();
    val
}

// ---------------------------------------------------------------------------
// 4. Custom Cloud TTS Configuration Dialog
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct SpeechCloudInput {
    pub base_url: String,
    pub model: String,
    pub voice: String,
    pub api_key: String,
}

const EM_SETPASSWORDCHAR_DLG: u32 = 0x00CC;

struct SpeechCloudModel {
    url_edit: HWND,
    model_edit: HWND,
    voice_edit: HWND,
    key_edit: HWND,
    error: String,
    out: Rc<RefCell<Option<SpeechCloudInput>>>,
}

impl SpeechCloudModel {
    fn layout_children(&self, hwnd: HWND, dpi: u32, font: HFONT) {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
            let cw = rc.right - rc.left;
            let edit_x = px(112);
            let edit_w = (cw - px(144)).max(160);
            for (idx, edit) in [
                self.url_edit,
                self.model_edit,
                self.voice_edit,
                self.key_edit,
            ]
            .into_iter()
            .enumerate()
            {
                let y = px(78 + (idx as i32) * 56);
                SendMessageW(edit, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
                let _ = MoveWindow(edit, edit_x, y, edit_w, px(20), true);
            }
        }
    }

    fn submit(&mut self) -> bool {
        let raw_url = get_win_text(self.url_edit);
        let trimmed_url = raw_url.trim();
        let base_url = if trimmed_url.is_empty() {
            String::new()
        } else {
            match crate::core::config::normalize_base_url(trimmed_url) {
                Ok(u) => u,
                Err(e) => {
                    self.error = e;
                    return false;
                }
            }
        };

        let raw_model = get_win_text(self.model_edit);
        let model = raw_model.trim();
        if model.chars().count() > 256 || model.chars().any(|c| (c as u32) < 32 || (c as u32) == 127)
        {
            self.error = "模型名称包含无效字符。".into();
            return false;
        }
        let model = if model.is_empty() {
            crate::platform::speech::DEFAULT_CLOUD_TTS_MODEL.to_string()
        } else {
            model.to_string()
        };

        let raw_voice = get_win_text(self.voice_edit);
        let voice = raw_voice.trim();
        if voice.chars().count() > 128 || voice.chars().any(|c| (c as u32) < 32 || (c as u32) == 127)
        {
            self.error = "音色名称包含无效字符。".into();
            return false;
        }
        let voice = if voice.is_empty() {
            crate::platform::speech::DEFAULT_CLOUD_TTS_VOICE.to_string()
        } else {
            voice.to_string()
        };

        let raw_key = get_win_text(self.key_edit);
        let key = raw_key.trim();
        if !key.is_empty()
            && (key.len() > 4096 || !key.bytes().all(|b| (0x21..=0x7E).contains(&b)))
        {
            self.error = "API 密钥包含无效字符，请重新检查。".into();
            return false;
        }

        *self.out.borrow_mut() = Some(SpeechCloudInput {
            base_url,
            model,
            voice,
            api_key: key.to_string(),
        });
        true
    }
}

impl FluentDialogModel for SpeechCloudModel {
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
        c.draw_text(
            "自定义云端 TTS 接口",
            D2D_RECT_F {
                left: 24.0 * sc,
                top: 16.0 * sc,
                right: w - 24.0 * sc,
                bottom: 40.0 * sc,
            },
            15.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        c.draw_text(
            "支持 OpenAI / 硅基流动 / Fish Audio / Kokoro 等 /v1/audio/speech 兼容接口。",
            D2D_RECT_F {
                left: 24.0 * sc,
                top: 40.0 * sc,
                right: w - 24.0 * sc,
                bottom: 58.0 * sc,
            },
            11.0 * sc,
            0,
            0,
            pal.muted,
            false,
        );

        let rows = [
            ("接口地址", "留空自动复用当前云端翻译接口（支持 HTTPS 或本机回环）"),
            ("模型名称", "例如 gpt-4o-mini-tts、tts-1、FunAudioLLM/CosyVoice2-0.5B"),
            ("音色名称", "例如 alloy、nova、shimmer 或服务商指定音色 ID"),
            ("API 密钥", "留空自动复用当前云端翻译密钥；本机 DPAPI 加密保存"),
        ];
        for (idx, (label, hint)) in rows.iter().enumerate() {
            let y = (70.0 + (idx as f32) * 56.0) * sc;
            c.draw_text(
                label,
                D2D_RECT_F {
                    left: 24.0 * sc,
                    top: y,
                    right: 98.0 * sc,
                    bottom: y + 34.0 * sc,
                },
                12.0 * sc,
                1,
                0,
                pal.ink,
                false,
            );
            let shell = D2D_RECT_F {
                left: 102.0 * sc,
                top: y,
                right: w - 24.0 * sc,
                bottom: y + 34.0 * sc,
            };
            draw_input_shell(c, shell, sc, &pal);
            c.draw_text(
                hint,
                D2D_RECT_F {
                    left: 104.0 * sc,
                    top: y + 36.0 * sc,
                    right: w - 24.0 * sc,
                    bottom: y + 52.0 * sc,
                },
                10.5 * sc,
                0,
                0,
                pal.muted,
                false,
            );
        }

        if !self.error.is_empty() {
            c.draw_text(
                &self.error,
                D2D_RECT_F {
                    left: 24.0 * sc,
                    top: h - 76.0 * sc,
                    right: w - 24.0 * sc,
                    bottom: h - 56.0 * sc,
                },
                11.5 * sc,
                0,
                0,
                pal.error,
                false,
            );
        }

        let by = h - 48.0 * sc;
        let bh = 34.0 * sc;
        let ok_r = D2D_RECT_F {
            left: w - 24.0 * sc - 92.0 * sc,
            top: by,
            right: w - 24.0 * sc,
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
            "保存配置",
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

pub fn open_speech_cloud_dialog(
    owner: HWND,
    initial: &SpeechCloudInput,
    palette: Palette,
) -> Option<SpeechCloudInput> {
    let result = Rc::new(RefCell::new(None));
    let out = Rc::clone(&result);
    let init = initial.clone();

    run_fluent_dialog(
        owner,
        "自定义云端 TTS 接口",
        500,
        378,
        palette,
        move |hwnd, dpi, font| {
            let url_edit = create_fluent_edit(hwnd, &init.base_url, 0, 0, 120, 20, 411, font);
            let model_edit = create_fluent_edit(hwnd, &init.model, 0, 0, 120, 20, 412, font);
            let voice_edit = create_fluent_edit(hwnd, &init.voice, 0, 0, 120, 20, 413, font);
            let key_edit = create_fluent_edit(hwnd, &init.api_key, 0, 0, 120, 20, 414, font);
            unsafe {
                SendMessageW(
                    key_edit,
                    EM_SETPASSWORDCHAR_DLG,
                    WPARAM('●' as usize),
                    LPARAM(0),
                );
                let _ = SetFocus(url_edit);
            }
            let model = SpeechCloudModel {
                url_edit,
                model_edit,
                voice_edit,
                key_edit,
                error: String::new(),
                out,
            };
            model.layout_children(hwnd, dpi, font);
            Box::new(model)
        },
    );

    let val = result.borrow().clone();
    val
}

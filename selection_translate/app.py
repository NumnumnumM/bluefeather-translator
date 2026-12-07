"""Windows desktop front end for selection translation."""

import ctypes
import hashlib
import queue
import sys
import threading
import time
import tkinter as tk
from ctypes import wintypes
from dataclasses import dataclass, field, replace
from pathlib import Path
from tkinter import font, ttk
from urllib.parse import urlsplit

from appearance import Appearance, TranslationIcons
from capture_activity import CaptureActivity
from cloud_backend import CloudBackend
from display_settings import DEFAULT_FONT_LABEL, load_display_settings, save_display_settings
from glossary import Glossary, load_glossary
from inference_settings import load_inference_device, save_inference_device
from interaction_settings import (
    application_name, load_interaction_settings, save_interaction_settings,
)
from history_store import HistoryStore, cache_key
from history_dialog import open_history_dialog
from model_profiles import ModelProfilesStore
from preferences import load_preferences, save_preferences
from reading_tools import WORD_PROMPT, Speech, is_word, show_source_editor, show_aligned_reading
from local_engine import MODEL_FILE, LocalEngine, app_directory
from model_settings import CloudSettings, load_model_settings, save_model_settings, validate_cloud_settings
from monitor_dpi import monitor_at
from motion import FRAME_MS, Animation, PageReveal, WindowFade, mix_color
from mouse_selection import MouseSelection
from popup_layout import format_popup_rich, popup_text_height, style_popup_text
from release_info import PRODUCT_NAME
from rich_text import RichText, as_rich_text
from screenshot_ocr import ScreenshotOcr
from settings_view import SettingsView
from translation_backend import (
    MAX_DOCUMENT_CHARS, TARGET_LANGUAGES, TranslationCancelled, TranslationError, resolve_document_target,
)
from tray_icon import TrayIcon
from uia_selection import UIASelection
from windows_lifecycle import SingleInstance, StartupRegistration
from windows_selection import WindowsSelection, copy_formatted_text


USER32 = ctypes.WinDLL("user32", use_last_error=True)


USER32.GetForegroundWindow.argtypes = ()
USER32.GetForegroundWindow.restype = wintypes.HWND
USER32.GetAncestor.argtypes = (wintypes.HWND, wintypes.UINT)
USER32.GetAncestor.restype = wintypes.HWND
USER32.GetWindowLongPtrW.argtypes = (wintypes.HWND, ctypes.c_int)
USER32.GetWindowLongPtrW.restype = ctypes.c_ssize_t
USER32.SetWindowLongPtrW.argtypes = (wintypes.HWND, ctypes.c_int, ctypes.c_ssize_t)
USER32.SetWindowLongPtrW.restype = ctypes.c_ssize_t
USER32.SetWindowPos.argtypes = (wintypes.HWND, wintypes.HWND, ctypes.c_int, ctypes.c_int,
                                ctypes.c_int, ctypes.c_int, wintypes.UINT)
USER32.SetWindowPos.restype = wintypes.BOOL
USER32.GetWindowRect.argtypes = (wintypes.HWND, ctypes.POINTER(wintypes.RECT))
USER32.GetWindowRect.restype = wintypes.BOOL

GA_ROOT = 2
GWL_EXSTYLE = -20
WS_EX_NOACTIVATE = 0x08000000
WS_EX_TOOLWINDOW = 0x00000080
SWP_NOACTIVATE = 0x0010
HWND_TOPMOST = wintypes.HWND(-1)
LOAD_MODEL = object()
RELOAD_MODEL = object()
UNLOAD_MODEL = object()
IDLE_UNLOAD = object()
MODEL_STATUS = {
    "idle": ("模型待加载", "muted", "加载模型"),
    "loading": ("正在加载模型…", "muted", None),
    "ready": ("模型就绪", "success", "重新加载模型"),
    "missing": ("缺少模型文件", "error", "选择模型"),
    "failed": ("模型加载失败", "error", "重试加载"),
    "cloud": ("云端 API", "muted", "配置云端 API"),
    "cloud_unconfigured": ("云端 API 待配置", "muted", "配置云端 API"),
}
MODEL_MISSING = "本地模型文件缺失。请从右上角的模型菜单选择 GGUF 文件，或切换到云端 API。"
CAPTURE_RECOGNIZING = "正在识别截屏文字…"
CAPTURE_LOADING = "正在加载本地模型…"
TRANSLATING = "正在翻译…"
CLOUD_TRANSLATING = "正在请求云端翻译…"


@dataclass(eq=False, slots=True)
class TranslationRequest:
    content: RichText
    target: str
    in_popup: bool
    glossary: Glossary
    screenshot: bool = False
    model_path: Path | None = None
    prompt_template: str | None = None
    stop: threading.Event = field(default_factory=threading.Event)
    cloud: CloudSettings | None = None
    kind: str = "translation"
    segments: list = field(default_factory=list)
    cache_id: str | None = None
    model_label: str = ""
    history_id: int | None = None
    cached: bool = False
    result: RichText = field(default_factory=lambda: RichText(""))
    pending_update: tuple | None = field(default=None, repr=False)


def monitor_work_area(position):
    monitor = monitor_at(position)
    return monitor.work if monitor else None


def replace_pending(work, item):
    try:
        work.get_nowait()
    except queue.Empty:
        pass
    work.put_nowait(item)


def _model_file_missing(path):
    try:
        path.stat()
    except (FileNotFoundError, NotADirectoryError):
        return True
    except OSError:
        # Let the engine report access errors and offer the normal retry action.
        pass
    return False


def window_handle(window):
    widget = window.winfo_id()
    return USER32.GetAncestor(widget, GA_ROOT) or widget


def connect_scrollbar(scrollbar, text):
    def on_scroll(first, last):
        scrollbar.set(first, last)
        needed = float(first) > 0 or float(last) < 1
        if needed and not scrollbar.winfo_manager():
            scrollbar.pack(side="right", fill="y", before=text)
        elif not needed and scrollbar.winfo_manager():
            scrollbar.pack_forget()

    scrollbar.configure(command=text.yview)
    text.configure(yscrollcommand=on_scroll)


def set_result_text(widget, raw, spacing, *, translation=False):
    display = format_popup_rich(as_rich_text(raw))
    widget.configure(state="normal")
    widget.delete("1.0", "end")
    if display.spans:
        base = font.nametofont(widget.cget("font"), root=widget)
        family, size = base.cget("family"), base.cget("size")
        position = 0
        for span in display.spans:
            styles = sorted(span.styles)
            tag = "inline-" + "-".join(styles)
            widget.tag_configure(tag, font=(family, size, *styles))
            widget.insert("end", display.text[position:span.start], ())
            widget.insert("end", display.text[span.start:span.end], (tag,))
            position = span.end
        widget.insert("end", display.text[position:], ())
    else:
        widget.insert("1.0", display.text)
    style_popup_text(widget, display.text, spacing=spacing, translation=translation)
    widget.mark_set("insert", "1.0")
    widget.configure(state="disabled")
    widget.yview_moveto(0)


def installed_fonts(root):
    preferred = (
        ("微软雅黑 UI", "Microsoft YaHei UI"),
        ("微软雅黑", "Microsoft YaHei"),
        ("等线", "DengXian"),
        ("宋体", "SimSun"),
        ("黑体", "SimHei"),
        ("楷体", "KaiTi"),
        ("仿宋", "FangSong"),
        ("Segoe UI Variable Text",),
        ("Segoe UI",),
        ("Arial",),
        ("Consolas",),
    )
    choices = {DEFAULT_FONT_LABEL: ""}
    families = {
        name for name in font.families(root) if not name.startswith("@")
        and not name.casefold().startswith(("wingdings", "webdings", "segoe fluent", "segoe mdl2"))
    }
    for aliases in preferred:
        family = next((name for name in aliases if name in families), None)
        if family:
            choices[aliases[0]] = family
            families.difference_update(aliases)
    for family in sorted(families, key=str.casefold):
        choices.setdefault(family, family)
    return choices


class TranslatorApp:
    def __init__(self, root, engine, instance, *, background=False):
        self.root = root
        self.engine = engine
        self.inference_device = load_inference_device()
        self.model_settings = load_model_settings(directory=engine.directory)
        self.profiles = ModelProfilesStore(self.model_settings, self.inference_device, directory=engine.directory)
        profile = self.profiles.current()
        self.model_settings, self.inference_device = profile.settings, profile.inference_device
        engine.set_preference(self.inference_device)
        self.preferences = load_preferences()
        self.history_error = None
        try:
            self.history = HistoryStore()
        except OSError as error:
            self.history = None
            self.history_error = str(error)
        self.speech = Speech(lambda message: self.events.put(("speech_error", message)))
        self._geometry_timer = None
        self._source_editor = None
        self.completed_request = None
        self.last_engine_activity = time.monotonic()
        self.idle_unload_pending = False
        if self.model_settings.backend == "local":
            engine.set_model(self._resolve_model_path(self.model_settings.model_path))
        self.instance = instance
        self.dpi_scale = root.winfo_fpixels("1i") / 96
        self.ui = Appearance(root, self._px)
        self.colors = self.ui.colors
        self.font_choices = installed_fonts(root)
        self.display = load_display_settings()
        self.result_font = font.Font(
            root, family=self._result_family(), size=self.display.font_size,
        )
        self.translate_icons = TranslationIcons(self.ui)
        self.tooltip = ActionTooltip(self)
        self.window_width = min(self._px(self.preferences.window_width), root.winfo_screenwidth() - self._px(40))
        self.window_height = min(self._px(self.preferences.window_height), root.winfo_screenheight() - self._px(84))
        self.events = queue.SimpleQueue()
        self.requests = queue.Queue()
        self.lookups = queue.Queue(maxsize=1)
        self.model_state = "idle"
        self.model_error = None
        self.pending_model_job = None
        self.shown_model = None
        self.next_model_check = 0.0
        self.next_stream_paint = 0.0
        self.pointer_serial = None
        self.latest_press = None
        self.interaction = load_interaction_settings()
        self.glossary = load_glossary()
        self.mouse = MouseSelection(self._pointer_selected, self._pointer_pressed)
        self.selection = WindowsSelection(
            lambda text: self._selection_event("selection", text),
            lambda message: self._selection_event("selection_error", message),
            settings=self.interaction, on_screenshot=lambda: self.events.put(("screenshot", None)),
        )
        self.screenshot_capture = ScreenshotOcr(
            root, engine.directory, self._screenshot_text, self._screenshot_error,
            on_cancel=self._screenshot_cancelled, on_recognizing=self._screenshot_recognizing,
        )
        self.screenshot_capture.layout = self.preferences.ocr_layout
        self.capture_popup = None
        self.screenshot_source = None
        self.screenshot_had_pin = False
        self.restore_after_screenshot = False
        self.active_request = None
        self.translation = RichText("")
        self.source_selection = RichText("")
        self.languages = {label: code for code, label in TARGET_LANGUAGES.items()}
        self.target = tk.StringVar(value=TARGET_LANGUAGES.get(self.preferences.target, TARGET_LANGUAGES["auto"]))
        self.popup_enabled = tk.BooleanVar(value=self.preferences.popup_enabled)
        self.startup = StartupRegistration()
        try:
            self.startup.migrate_legacy()
            startup_enabled = self.startup.enabled()
        except OSError:
            startup_enabled = False
        self.startup_enabled = tk.BooleanVar(value=startup_enabled)
        self.icon_path = engine.directory / "assets" / "translator.ico"
        self.tray = TrayIcon(
            self.icon_path,
            lambda: self.events.put(("tray_open", None)),
            lambda: self.events.put(("tray_exit", None)),
            on_screenshot=lambda: self.events.put(("screenshot", None)),
            on_toggle_startup=lambda: self.events.put(("tray_startup", None)),
            startup_enabled=self.startup_enabled.get(),
        )
        self.tray_ready = False
        self._build()
        self.popup = SelectionPopup(self)
        if self.history_error:
            self._status(self.history_error, self.colors["error"])

        try:
            self.tray.start()
            self.tray_ready = True
        except RuntimeError:
            self.settings_view.tray_hint.configure(text="通知区域图标不可用，关闭窗口将退出程序。")
            self._status("通知区域图标暂不可用，关闭窗口将退出。", self.colors["error"])
        try:
            self.selection.start()
        except RuntimeError as error:
            self._status(str(error), self.colors["error"])

        if not background and self.model_settings.backend == "local":
            self._request_model_load()
        threading.Thread(target=self._run_engine, name="translation", daemon=True).start()
        threading.Thread(target=self._read_selections, name="selection-reader", daemon=True).start()
        self._toggle_popup()
        if not background or not self.tray_ready:
            self.show_main()
        self.root.after(35, self._drain_events)

    def _build(self):
        root = self.root
        px = self._px
        c = self.colors
        root.title(PRODUCT_NAME)
        root.iconphoto(True, *(self.ui.icons.image("brand", size) for size in (16, 24, 32, 48, 64)))
        root.configure(bg=c["base"])
        root.minsize(min(px(650), self.window_width), min(px(360), self.window_height))
        self._center_window()
        root.protocol("WM_DELETE_WINDOW", self.hide_main)
        root.bind("<Escape>", self._escape)
        root.bind("<Control-Return>", self._translate_input)
        root.bind("<Configure>", self._remember_window, add="+")

        status_row = tk.Frame(root, bg=c["base"], padx=px(22))
        self.status = self.ui.label(status_row, "", color=c["muted"], size=9)
        self.status.configure(anchor="w", justify="left")
        self.status.pack(fill="x", pady=(0, px(6)))
        self.status.bind("<Configure>", self._wrap_status)
        self.status_row = status_row

        pages = tk.Frame(root, bg=c["base"])
        pages.pack(fill="both", expand=True)
        self.pages = pages
        self.page_reveal = PageReveal(pages, distance=px(6), enabled=self.ui.motion)
        self.translation_page = tk.Frame(pages, bg=c["base"])
        toolbar = tk.Frame(self.translation_page, bg=c["chrome"], padx=px(22), pady=px(10))
        toolbar.pack(fill="x")
        self.ui.label(toolbar, "目标语言", color=c["muted"], bg=c["chrome"]).pack(side="left", padx=(0, px(11)))
        language_picker = ttk.Combobox(
            toolbar, textvariable=self.target, values=list(self.languages), style="Win.TCombobox",
            state="readonly", width=15, font=(self.ui.font, 10),
        )
        language_picker.pack(side="left")
        language_picker.bind("<<ComboboxSelected>>", self._change_target)
        self._build_model_menu(toolbar)
        self.page_button = self.ui.button(
            toolbar, "设置", self._toggle_settings, primary=False, compact=True, flat=True,
            bg=c["chrome"], icon="gear", icon_only=True,
        )
        self.page_button.pack(side="right", padx=(0, px(8)))
        self.tooltip.attach(self.page_button, "设置")
        self.history_button = self.ui.button(
            toolbar, "历史与收藏", self._open_history,
            primary=False, compact=True, flat=True, bg=c["chrome"], icon="history", icon_only=True,
        )
        self.history_button.pack(side="right", padx=(0, px(6)))
        self.tooltip.attach(self.history_button, "历史与收藏")
        self._divider(self.translation_page)

        panes = tk.Frame(self.translation_page, bg=c["base"], padx=px(22), pady=px(14))
        panes.columnconfigure((0, 2), weight=1, uniform="panels")
        panes.rowconfigure(0, weight=1)
        panes.pack(fill="both", expand=True)
        separator = tk.Frame(panes, bg=c["border"], width=max(1, px(1)))
        separator.grid(row=0, column=1, sticky="ns", padx=px(18))

        _, self.source, source_header = self._panel(panes, 0, "原文", False)
        self.ui.button(source_header, "校正原文", self._edit_main_source,
                       primary=False, compact=True, flat=True).pack(side="right")
        self.result_title, self.result, result_header = self._panel(panes, 2, "译文", True)
        self.copy_button = self.ui.button(
            result_header, "复制译文", self._copy, primary=False, compact=True, flat=True,
            icon="copy", icon_only=True,
        )
        self.copy_button.pack(side="right")
        self.copy_button.state(["disabled"])
        self.tooltip.attach(self.copy_button, "复制译文")

        self._divider(self.translation_page)
        self.translation_footer = tk.Frame(self.translation_page, bg=c["base"], padx=px(22), pady=px(9))
        self.translation_footer.pack(fill="x")
        self.screenshot_button = self.ui.button(
            self.translation_footer, "截屏翻译", self._start_screenshot, primary=False, flat=True, icon="screenshot",
        )
        self.screenshot_button.pack(side="left")
        self.tooltip.attach(self.screenshot_button, lambda: f"截屏翻译 · {self.interaction.screenshot.label}")
        for title, action in (
            ("对照", lambda: self._read_aligned(self.completed_request)),
            ("词卡", self._main_word_card),
            ("朗读", lambda: self.speech.speak(self.translation.text)),
            ("停止朗读", self.speech.stop),
        ):
            self.ui.button(self.translation_footer, title, action, primary=False, compact=True, flat=True).pack(
                side="left", padx=(px(4), 0),
            )
        self.translate_button = self.ui.button(self.translation_footer, "翻译", self._translate_input)
        self.translate_button.configure(width=7)
        self.translate_button.pack(side="right")
        self.ui.label(
            self.translation_footer, "Ctrl + Enter", color=c["muted"], size=9, latin=True,
        ).pack(side="right", padx=(0, px(12)))
        self.cancel_button = self.ui.button(
            self.translation_footer, "取消翻译", lambda: self._cancel_translation(in_popup=False),
            primary=False, compact=True,
        )

        self.settings_view = SettingsView(pages, self, set_result_text)
        self._show_configured_model()
        self._show_view(False, animate=False)
        root.update_idletasks()
        self.ui.decorate(root)

    def _build_model_menu(self, toolbar):
        px, c = self._px, self.colors
        self.model_status = self.ui.button(
            toolbar, "", self._toggle_model_menu, primary=False, compact=True,
        )
        self.model_status.configure(style="Model.Win.Quiet.TButton")
        self.model_status.pack(side="right")
        self.model_menu = tk.Toplevel(self.root, bg=c["surface"], highlightthickness=max(1, px(1)),
                                      highlightbackground=c["border"])
        self.model_menu.withdraw()
        self.model_menu.overrideredirect(True)
        self.model_menu_fade = WindowFade(self.model_menu, enabled=self.ui.motion)
        panel = tk.Frame(self.model_menu, bg=c["surface"], padx=px(10), pady=px(8))
        panel.pack(fill="both", expand=True)
        self.model_heading = self.ui.label(panel, "当前模型", size=9, bg=c["surface"], color=c["muted"])
        self.model_heading.pack(anchor="w")
        self.model_name = self.ui.label(panel, "", bg=c["surface"], bold=True, latin=True)
        self.model_name.configure(wraplength=px(226), justify="left")
        self.model_name.pack(anchor="w", pady=(px(2), 0))
        self.model_device = self.ui.label(panel, "", bg=c["surface"], size=9, color=c["muted"])
        self.model_device.pack(anchor="w", pady=(px(2), px(6)))
        self._divider(panel)
        self.model_load_button = self.ui.button(
            panel, "加载模型", self._model_action, primary=False, compact=True,
            flat=True, bg=c["surface"], icon="reload",
        )
        self.model_load_button.pack(fill="x", pady=(px(6), 0))
        self.model_menu.bind("<Escape>", lambda _event: self._close_model_menu(restore_focus=True))
        self.model_menu.bind("<ButtonPress>", self._dismiss_model_menu_outside)
        self.root.bind("<Unmap>", self._model_menu_unmap, add="+")

    def _toggle_model_menu(self):
        if self.model_menu.state() == "normal":
            self._close_model_menu(restore_focus=True)
            return
        self._update_model_name()
        self.model_menu.update_idletasks()
        button = self.model_status
        width = max(self._px(210), self.model_menu.winfo_reqwidth())
        height = self.model_menu.winfo_reqheight()
        right = button.winfo_rootx() + button.winfo_width()
        top = button.winfo_rooty() + button.winfo_height() + self._px(4)
        work = monitor_work_area((right, top))
        left = right - width
        if work is not None:
            left = min(max(work.left, left), max(work.left, work.right - width))
            if top + height > work.bottom:
                top = max(work.top, button.winfo_rooty() - height - self._px(4))
        self.model_menu.geometry(f"{width}x{height}+{left}+{top}")
        self.model_menu_fade.show()
        self.model_menu.lift()
        self.model_menu.update_idletasks()
        self.model_menu.grab_set()
        (self.model_menu if self.model_load_button.instate(["disabled"]) else self.model_load_button).focus_force()

    def _close_model_menu(self, *, restore_focus=False):
        if self.model_menu.state() == "normal":
            if self.model_menu.grab_current() == self.model_menu:
                self.model_menu.grab_release()
            self.model_menu.withdraw()
            self.model_menu_fade.reset()
            if restore_focus:
                self.model_status.focus_set()
        return "break"

    def _model_menu_unmap(self, event):
        if event.widget == self.root:
            self._close_model_menu()

    def _dismiss_model_menu_outside(self, event):
        window = self.model_menu
        x, y = window.winfo_rootx(), window.winfo_rooty()
        if not (x <= event.x_root < x + window.winfo_width() and y <= event.y_root < y + window.winfo_height()):
            return self._close_model_menu(restore_focus=True)
        return None

    def _divider(self, parent):
        line = tk.Frame(parent, bg=self.colors["border"], height=max(1, self._px(1)))
        line.pack(fill="x")
        return line

    def _result_family(self):
        family = self.display.font_family
        return family if family in self.font_choices.values() and family else self.ui.font

    def _apply_display_settings(self, updated):
        if updated == self.display:
            return True
        try:
            save_display_settings(updated)
        except OSError:
            self._status("无法保存显示设置，请检查账户的应用数据目录。", self.colors["error"])
            return False
        self.display = updated
        self.result_font.configure(family=self._result_family(), size=updated.font_size)
        if self.translation.text:
            self._set_result(self.translation, preserve_view=True)
        self.popup.refresh_display()
        if self.capture_popup is not None:
            self.capture_popup.refresh_display()
        self._status("")
        return True

    def _show_view(self, settings, *, animate=True, section=None):
        self._close_model_menu()
        self.tooltip.hide()
        if settings:
            self._refresh_startup()
            if section is not None:
                self.settings_view.select(section, animate=animate and self.settings_open)
        elif getattr(self, "settings_open", False):
            self.settings_view.model.cancel_connection_check()
        self.settings_open = settings
        self.page_reveal.show(self.settings_view if settings else self.translation_page, animate=animate)

    def _toggle_settings(self):
        self._show_view(not self.settings_open)

    def _resolve_model_path(self, path):
        return self.engine.directory / path if path is not None else None

    def _selected_model(self):
        return self._resolve_model_path(self.model_settings.model_path) or self.engine.directory / "model" / MODEL_FILE

    def _update_model_name(self):
        if self.model_settings.backend == "cloud":
            cloud = self.model_settings.cloud
            identity = ("cloud", cloud.model, cloud.base_url)
            if self.shown_model != identity:
                self.shown_model = identity
                self.model_heading.configure(text="云端模型")
                self.model_name.configure(text=cloud.model or "尚未设置")
                try:
                    host = urlsplit(cloud.base_url).hostname
                except ValueError:
                    host = None
                self.model_device.configure(text=host or "OpenAI 兼容 API")
            return
        active = self.engine.active_model()
        selected = self._selected_model()
        backend = self.engine.active_backend() if active else None
        fallback = self.engine.fallback_reason if backend == "cpu" else None
        identity = (active, selected, backend, fallback)
        if identity == self.shown_model:
            return
        self.shown_model = identity
        self.model_heading.configure(text="当前模型" if active else "已选模型")
        self.model_name.configure(text=self._model_label(active or selected))
        device = {
            "vulkan": "GPU（Vulkan）",
            "cpu": "CPU（GPU 回退）" if fallback else "CPU",
        }.get(backend, "尚未加载")
        self.model_device.configure(text=device)

    @staticmethod
    def _model_label(path):
        return "Hy-MT2 1.8B" if path.name == MODEL_FILE else path.stem

    def _show_configured_model(self):
        cloud = self.model_settings.backend == "cloud"
        if cloud:
            try:
                validate_cloud_settings(self.model_settings.cloud)
            except ValueError:
                self._show_model_state("cloud_unconfigured")
            else:
                self._show_model_state("cloud")
        elif _model_file_missing(self._selected_model()):
            self._show_model_state("missing", MODEL_MISSING)
        else:
            self._show_model_state("idle")

    def apply_model_settings(self, settings, *, inference_device=None, profile_name=None):
        previous = self.model_settings
        changed_model = (self._resolve_model_path(settings.model_path)
                         != self._resolve_model_path(previous.model_path))
        device = self.inference_device if inference_device is None else inference_device
        committed = self.profiles.commit(settings, device, name=profile_name)
        settings, device = committed.settings, committed.inference_device
        try:
            save_model_settings(settings, directory=self.engine.directory)
            save_inference_device(device)
        except (OSError, ValueError):
            pass  # The profile file is authoritative and has already been committed.
        self.model_settings = settings
        device_changed = device != self.inference_device
        self.inference_device = device
        if device_changed:
            self.engine.set_preference(device)
        device_saved = True
        changed_backend = previous.backend != settings.backend
        if previous.model_path != settings.model_path or changed_backend or previous.cloud != settings.cloud:
            self.settings_view.model.refresh_settings()
        self.settings_view.model.refresh_prompt()
        self.settings_view.model.refresh_profiles()
        if profile_name is not None:
            self.settings_view.model.refresh_settings(force=True)
        if settings.backend == "cloud":
            if changed_backend or previous.cloud != settings.cloud:
                self._cancel_translation()
            self.pending_model_job = None
            if changed_backend:
                self.requests.put_nowait(UNLOAD_MODEL)
            self._show_configured_model()
            return device_saved
        if changed_backend:
            self._cancel_translation()
            self._show_configured_model()
            self._request_model_load()
            return device_saved
        if changed_model or (self.model_state == "missing" and not _model_file_missing(self._selected_model())):
            if self.pending_model_job is None:
                self.pending_model_job = LOAD_MODEL
            if self.active_request is not None:
                self._status("已保存，当前翻译完成后切换模型。")
            self._queue_model_reload()
        elif device_changed and device_saved:
            self._reload_for_inference_preference()
        self._update_model_name()
        return device_saved

    def _queue_model_reload(self):
        if self.pending_model_job is not None and self.active_request is None:
            try:
                self.requests.put_nowait(self.pending_model_job)
            except queue.Full:
                return
            self.pending_model_job = None
            self._show_model_state("loading")

    def _reload_for_inference_preference(self):
        if self.active_request is not None or self.model_state == "loading":
            self._status("推理设备将在下次翻译时切换。")
        elif self.model_state in ("ready", "failed"):
            self._show_model_state("idle")
            self._request_model_load()
        else:
            self._status("")

    def _set_glossary(self, glossary):
        self.glossary = glossary

    def apply_interaction(self, settings):
        previous = self.interaction
        self.selection.configure(settings)
        try:
            save_interaction_settings(settings)
        except OSError as error:
            self.selection.configure(previous)
            raise OSError("无法保存快捷键与应用规则，请检查应用数据目录。") from error
        self.interaction = settings
        self.settings_view.refresh_shortcuts()
        if self.popup.source and not self.popup.pinned and application_name(self.popup.source) in settings.shortcut_only:
            self._dismiss_popup()
        self._status("")

    def _panel(self, parent, column, title, read_only):
        px = self._px
        c = self.colors
        panel = tk.Frame(parent, bg=c["base"])
        panel.grid(row=0, column=column, sticky="nsew")
        header = tk.Frame(panel, bg=c["base"], height=px(28))
        header.pack(fill="x")
        header.pack_propagate(False)
        heading = self.ui.label(header, title, size=10, color=c["muted"])
        heading.pack(side="left")

        content = tk.Frame(panel, bg=c["base"])
        content.pack(fill="both", expand=True, pady=(px(9), 0))
        scrollbar = ttk.Scrollbar(content, orient="vertical", style="Win.Vertical.TScrollbar")
        text = tk.Text(
            content, height=3, width=4, wrap="word", bg=c["base"], fg=c["ink"],
            font=self.result_font if read_only else (self.ui.font, 12),
            spacing2=0 if read_only else px(3), spacing3=0 if read_only else px(4), insertbackground=c["ink"],
            selectbackground=c["selection"], selectforeground=c["selection_ink"],
            relief="flat", highlightthickness=0, padx=0, pady=px(2), undo=not read_only,
        )
        text.pack(side="left", fill="both", expand=True)
        connect_scrollbar(scrollbar, text)
        if read_only:
            text.configure(state="disabled")
        return heading, text, header

    def _wrap_status(self, event):
        width = max(self._px(80), event.width)
        if int(self.status.cget("wraplength")) != width:
            self.status.configure(wraplength=width)

    def _px(self, value):
        return round(value * self.dpi_scale)

    def _center_window(self):
        width, height = self.window_width, self.window_height
        x = (self.root.winfo_screenwidth() - width) // 2
        y = (self.root.winfo_screenheight() - height) // 3
        saved_x, saved_y = self.preferences.window_x, self.preferences.window_y
        if saved_x is not None and saved_y is not None:
            work = monitor_work_area((saved_x, saved_y))
            if work is not None:
                width, height = min(width, work.right - work.left), min(height, work.bottom - work.top)
                x = max(work.left, min(saved_x, work.right - width))
                y = max(work.top, min(saved_y, work.bottom - height))
        self.root.geometry(f"{width}x{height}+{x}+{y}")

    def _selection_event(self, kind, text):
        if not self.screenshot_capture.active and self._source_editor is None:
            self.events.put((kind, (text, self.selection.get_cursor_position())))

    def update_preferences(self, **changes):
        updated = replace(self.preferences, **changes)
        if updated == self.preferences:
            return True
        try:
            save_preferences(updated)
        except OSError:
            self._status("无法保存使用偏好，请检查应用数据目录。", self.colors["error"])
            return False
        self.preferences = updated
        self.screenshot_capture.layout = updated.ocr_layout
        return True

    def _change_popup_preference(self):
        if self.update_preferences(popup_enabled=self.popup_enabled.get()):
            self._toggle_popup()
        else:
            self.popup_enabled.set(self.preferences.popup_enabled)

    def _remember_window(self, event):
        if event.widget is not self.root or not self.root.winfo_viewable():
            return
        if self._geometry_timer is not None:
            self.root.after_cancel(self._geometry_timer)
        self._geometry_timer = self.root.after(450, self._save_window)

    def _save_window(self):
        if self._geometry_timer is not None:
            self.root.after_cancel(self._geometry_timer)
        self._geometry_timer = None
        state = self.root.state()
        if state == "zoomed":
            self.update_preferences(maximized=True)
        elif state == "normal" and self.root.winfo_viewable():
            self.update_preferences(
                window_width=max(650, round(self.root.winfo_width() / self.dpi_scale)),
                window_height=max(360, round(self.root.winfo_height() / self.dpi_scale)),
                window_x=self.root.winfo_x(), window_y=self.root.winfo_y(), maximized=False,
            )

    def _check_idle_model(self):
        seconds = self.preferences.idle_minutes * 60
        if (seconds and self.model_settings.backend == "local" and self.model_state == "ready"
                and self.active_request is None and self.pending_model_job is None
                and not self.idle_unload_pending and time.monotonic() - self.last_engine_activity >= seconds):
            self.idle_unload_pending = True
            self.requests.put_nowait(IDLE_UNLOAD)

    def _cache_identity(self, request):
        if request.cloud is not None:
            credential_scope = hashlib.sha256(request.cloud.api_key.encode("utf-8")).hexdigest()
            identity = ("cloud", request.cloud.base_url, request.cloud.model, credential_scope, request.kind)
        else:
            path = self._resolve_model_path(request.model_path) or self.engine.directory / "model" / MODEL_FILE
            try:
                stat = path.stat()
                version = (stat.st_size, stat.st_mtime_ns)
            except OSError:
                version = None
            identity = ("local", str(path.absolute()), version, request.kind)
        return cache_key(request.content, request.target, identity, request.prompt_template, request.glossary)

    def _store_result(self, request, result):
        request.result = as_rich_text(result)
        if self.history is None:
            return
        if self.preferences.history_enabled:
            try:
                request.history_id = self.history.record(
                    request.content, request.result, request.target, request.model_label,
                    kind=request.kind, segments=request.segments,
                )
            except OSError:
                return "译文已完成，历史记录保存失败。"
        if self.preferences.cache_enabled and not request.cached:
            try:
                self.history.cache_put(request.cache_id, request.result, segments=request.segments)
            except OSError:
                pass

    def reuse_history(self, record):
        self._cancel_translation(show_status=False)
        self.source_selection = record.source
        self.source.delete("1.0", "end")
        self.source.insert("1.0", record.source.text)
        self.source.edit_reset()
        if record.target in TARGET_LANGUAGES:
            self.target.set(TARGET_LANGUAGES[record.target])
            self.update_preferences(target=record.target)
        self._set_result(record.result)
        self.completed_request = TranslationRequest(
            record.source, record.target, False, self.glossary, kind=record.kind,
            model_label=record.model_label, history_id=record.id,
            segments=list(record.segments) or [(record.source, record.result)], result=record.result,
        )
        self._show_view(False)
        self.show_main()

    def _favourite(self, request):
        if self.history is None:
            self._status(self.history_error, self.colors["error"])
            return
        if request is None or not request.result.text:
            self._status("翻译完成后可收藏。")
            return
        try:
            identity = request.history_id
            if identity is None or self.history.get(identity) is None:
                identity = self.history.record(
                    request.content, request.result, request.target, request.model_label,
                    kind=request.kind, segments=request.segments,
                )
            if identity is None:
                self._status("收藏已满，请先整理历史记录。")
                return
            self.history.set_favourite(identity, True)
            request.history_id = identity
        except OSError:
            self._status("无法保存收藏。", self.colors["error"])
        else:
            self._status("已加入收藏。", self.colors["success"])

    def _read_aligned(self, request):
        if request is None or not request.result.text:
            self._status("翻译完成后可查看段落对照。")
            return
        show_aligned_reading(self, tuple(request.segments) or [(request.content, request.result)], set_result_text)

    def _open_history(self):
        if self.history is None:
            self._status(self.history_error, self.colors["error"])
            return
        open_history_dialog(self, set_result_text)

    def _main_word_card(self):
        text = self.source.get("1.0", "end-1c").strip()
        if is_word(text):
            self._submit(text, kind="word")
        else:
            self._status("在原文中输入或选中一个单词后，点击「词卡」。")

    def _edit_main_source(self):
        value = self.source.get("1.0", "end-1c")
        if not value.strip():
            self._status("请先输入或选取原文。")
            return
        self._open_source_editor(value, popup=None)

    def _open_source_editor(self, text, *, popup):
        if self._source_editor is not None and self._source_editor.winfo_exists():
            self._source_editor.lift()
            return
        self._cancel_translation(in_popup=popup is not None)
        if popup is not None:
            popup.window.withdraw()

        def restore():
            self._source_editor = None
            if popup is not None and popup.source is not None:
                popup._show()

        def save(value):
            self._source_editor = None
            if popup is not None:
                popup.selection = RichText(value)
                self._submit(popup.selection, in_popup=True, screenshot=True)
            else:
                self.source_selection = RichText(value)
                self.source.delete("1.0", "end")
                self.source.insert("1.0", value)
                self._translate_input()

        self._source_editor = show_source_editor(
            self, text, save, restore, anchor=popup.position if popup is not None else None,
        )

    def _start_screenshot(self):
        if self._source_editor is not None and self._source_editor.winfo_exists():
            self._source_editor.lift()
            return
        if self.screenshot_capture.active:
            return
        self.screenshot_had_pin = self.popup.pinned
        if self.screenshot_had_pin:
            self.popup.window.withdraw()
        else:
            self._dismiss_popup()
        self.screenshot_source = USER32.GetForegroundWindow()
        self.restore_after_screenshot = (self.root.state() == "normal"
                                         and self.screenshot_source == window_handle(self.root))
        if self.restore_after_screenshot:
            self.root.withdraw()
        if self.restore_after_screenshot or self.screenshot_had_pin:
            self.root.update_idletasks()
        # Flush the compositor after a tray menu or application window has closed.
        ctypes.windll.dwmapi.DwmFlush()
        self.screenshot_capture.start()

    def _screenshot_cancelled(self):
        if self.capture_popup is not None:
            self.capture_popup.dismiss()
        if self.screenshot_had_pin:
            self.screenshot_had_pin = False
            self.popup.refresh_display()
        if self.restore_after_screenshot:
            self.show_main()
        self.restore_after_screenshot = False

    def _capture_card(self, position):
        if self.capture_popup is None:
            self.capture_popup = SelectionPopup(self)
        if self.capture_popup.source is None:
            source = USER32.GetForegroundWindow() or self.screenshot_source or window_handle(self.root)
            self.capture_popup.prepare("", source, position, dismiss_on_focus_loss=False)
        return self.capture_popup

    def _screenshot_recognizing(self, position):
        self._capture_card(position).recognizing()

    def _use_capture_card(self, position, text=""):
        card = self._capture_card(position)
        self.screenshot_had_pin = False
        self.restore_after_screenshot = False
        self._dismiss_popup()
        self.popup, self.capture_popup = card, self.popup
        self.popup.selection = as_rich_text(text)

    def _screenshot_text(self, text, position):
        self._use_capture_card(position, text)
        self._submit(text, in_popup=True, screenshot=True)

    def _screenshot_error(self, message, position):
        if self.screenshot_had_pin:
            self._screenshot_cancelled()
            self.popup.capture_error(message)
            return
        self._use_capture_card(position)
        self.popup.start("截屏翻译")
        self.popup.complete(message, error=True)

    def show_main(self):
        self._refresh_startup()
        self._sync_theme()
        self.root.deiconify()
        if self.preferences.maximized:
            self.root.state("zoomed")
        self.ui.decorate(self.root)
        self.root.lift()
        self.root.focus_force()

    def hide_main(self):
        self._save_window()
        if self.tray_ready:
            if not self.popup.pinned:
                self._dismiss_popup()
            self.root.withdraw()
        else:
            self.close()

    def _escape(self, _event):
        if self.settings_open:
            self._show_view(False)
        else:
            self.root.iconify()

    def _change_startup(self, desired=None):
        if desired is None:
            desired = self.startup_enabled.get()
        try:
            self.startup.set_enabled(desired)
        except OSError as error:
            try:
                self.startup_enabled.set(self.startup.enabled())
            except OSError:
                self.startup_enabled.set(not desired)
            self._status(f"无法修改开机启动。{error}", self.colors["error"])
        else:
            self.startup_enabled.set(desired)
            self._status("已开启开机启动。" if desired else "已关闭开机启动。", self.colors["success"])
        self.tray.set_startup_enabled(self.startup_enabled.get())

    def _refresh_startup(self):
        try:
            enabled = self.startup.enabled()
        except OSError:
            return
        self.startup_enabled.set(enabled)
        self.tray.set_startup_enabled(enabled)

    def _show_near_pointer(self, position):
        root = self.root
        self._sync_theme()
        self._show_view(False)
        x, y = position or root.winfo_pointerxy()
        work = monitor_work_area((x, y))
        if work is not None:
            width = max(root.winfo_width(), root.minsize()[0])
            height = max(root.winfo_height(), root.minsize()[1])
            x = min(max(work.left, x + self._px(14)), max(work.left, work.right - width - self._px(16)))
            y = min(max(work.top, y + self._px(18)), max(work.top, work.bottom - height - self._px(45)))
            root.geometry(f"+{x}+{y}")
        root.deiconify()
        self.ui.decorate(root)
        root.attributes("-topmost", True)
        root.lift()
        root.after(220, lambda: root.attributes("-topmost", False))

    def _status(self, text, color=None):
        self.status.configure(text=text, fg=color or self.colors["muted"])
        if text and not self.status_row.winfo_manager():
            self.status_row.pack(side="bottom", fill="x", before=self.pages)
        elif not text and self.status_row.winfo_manager():
            self.status_row.pack_forget()

    def _show_model_state(self, state, error=None):
        label, _, action = MODEL_STATUS[state]
        if state == "ready" and self.model_state != "ready":
            self.last_engine_activity = time.monotonic()
        self.model_state = state
        self._model_status_icon()
        self.model_status.configure(text=label)
        self._update_model_name()
        self.settings_view.model.refresh_model_state()
        if action is None:
            self.model_load_button.configure(text="正在加载…")
            self.model_load_button.state(["disabled"])
        else:
            self.model_load_button.configure(text=action)
            self.model_load_button.state(["!disabled"])

        previous_error, self.model_error = self.model_error, error
        status = self.status.cget("text")
        if error and status != "正在翻译…":
            self._status(error, self.colors["error"])
        elif previous_error and status == previous_error:
            self._status("")

    def _model_status_icon(self):
        _, color, _ = MODEL_STATUS[self.model_state]
        icons, px = self.ui.icons, self._px
        dot = icons.image("dot", px(9), self.colors[color], canvas_size=(px(14), px(16)))
        self.model_status.configure(image=dot, compound="left")

    def _sync_theme(self):
        previous = self.ui.sync_system_theme()
        if previous is not None:
            self._model_status_icon()
            self.settings_view.refresh_theme()
            self.popup.refresh_theme(previous)
            if self.capture_popup is not None:
                self.capture_popup.refresh_theme(previous)

    def _request_model_load(self):
        if self.model_settings.backend == "cloud" or self.model_state not in ("idle", "failed"):
            return
        self._show_model_state("loading")
        try:
            self.requests.put_nowait(LOAD_MODEL)
        except queue.Full:
            # A waiting translation loads the model through the same worker.
            pass

    def _model_action(self):
        self._close_model_menu(restore_focus=True)
        if self.model_state in ("missing", "cloud", "cloud_unconfigured"):
            self._show_view(True, section="model")
        elif self.model_state == "ready":
            if self.pending_model_job is not RELOAD_MODEL:
                self.pending_model_job = RELOAD_MODEL
                if self.active_request is not None:
                    self._status("当前翻译结束后将重新加载模型。")
                self._queue_model_reload()
        else:
            self._request_model_load()

    def _set_result(self, value, *, preserve_view=False):
        view = self.result.index("@0,0") if preserve_view and self.translation.text else None
        self.translation = as_rich_text(value)
        set_result_text(self.result, self.translation, self._px(self.display.spacing), translation=True)
        if view is not None:
            self.result.yview(view)
        self.copy_button.state(["!disabled"] if self.translation.text else ["disabled"])

    def _translate_input(self, _event=None):
        if self.settings_open:
            return "break"
        text = self.source.get("1.0", "end-1c")
        if not text.strip():
            self._status("请先选中或输入文字。", self.colors["error"])
            return "break"
        self._submit(self.source_selection if text == self.source_selection.text else RichText(text))
        return "break"

    def _change_target(self, _event):
        self.update_preferences(target=self.languages[self.target.get()])
        if self.source.get("1.0", "end-1c").strip():
            self._translate_input()

    def _submit(self, text, *, in_popup=False, screenshot=False, kind="translation"):
        content = as_rich_text(text)
        if len(content.text) > MAX_DOCUMENT_CHARS:
            message = f"一次最多翻译 {MAX_DOCUMENT_CHARS:,} 个字符，请缩短选区。"
            if in_popup:
                self.popup.start("截屏翻译" if screenshot else "划词翻译")
                self.popup.complete(message, error=True)
            else:
                self._status(message, self.colors["error"])
            return
        target = resolve_document_target(content.text, self.languages[self.target.get()])
        self._cancel_translation()
        cloud = self.model_settings.cloud if self.model_settings.backend == "cloud" else None
        if cloud is not None:
            try:
                cloud = validate_cloud_settings(cloud)
            except ValueError as error:
                if in_popup:
                    self.popup.start(TARGET_LANGUAGES[target])
                    self.popup.complete(str(error), error=True)
                else:
                    self._status(str(error), self.colors["error"])
                return
        request = TranslationRequest(
            content, target, in_popup, self.glossary, screenshot=screenshot,
            model_path=self.model_settings.model_path, prompt_template=self.model_settings.prompt_template,
            cloud=cloud,
        )
        request.kind = kind
        if kind == "word":
            request.prompt_template = WORD_PROMPT
        request.model_label = (cloud.model if cloud else self._model_label(self._selected_model()))
        request.cache_id = self._cache_identity(request)
        self.last_engine_activity = time.monotonic()
        self.active_request = request
        self.next_stream_paint = 0.0
        message = CLOUD_TRANSLATING if cloud is not None else TRANSLATING
        if in_popup:
            if screenshot and cloud is None and (
                self.engine.needs_load() or self.engine.active_model() != self._selected_model()
            ):
                message = CAPTURE_LOADING
            self.popup.start(TARGET_LANGUAGES[target], message=message, show_activity=screenshot)
            self.popup.request = request
        else:
            self.completed_request = None
            if not self.popup.pinned:
                self.popup.dismiss()
            self._set_result("")
            self.result_title.configure(text=f"译文 · {TARGET_LANGUAGES[target]}")
            self._status(message)
            self.cancel_button.pack(side="right", padx=(0, self._px(10)))
        if self.preferences.cache_enabled and self.history is not None:
            try:
                cached = self.history.cache_get(request.cache_id)
            except OSError:
                cached = None
            if cached is not None:
                request.cached = True
                try:
                    request.segments = list(self.history.cache_segments(request.cache_id))
                except OSError:
                    request.segments = []
                if not request.segments:
                    request.segments = [(content, cached)]
                self.events.put(("result", (request, cached)))
                return
        self.requests.put_nowait(request)

    def _cancel_translation(self, *, in_popup=None, show_status=True):
        request = self.active_request
        if request is None or (in_popup is not None and request.in_popup != in_popup):
            return
        self.active_request = None
        request.stop.set()
        request.pending_update = None
        if request.in_popup:
            if show_status:
                self.popup.cancel()
        else:
            self.cancel_button.pack_forget()
            if show_status:
                self._status("已取消翻译。")

    def _copy(self):
        if self.translation.text:
            try:
                self._copy_result(self.translation, self.root)
            except (OSError, tk.TclError):
                self._status("无法复制译文，请再试一次。", self.colors["error"])
            else:
                self._status("已复制译文。", self.colors["success"])

    def _copy_result(self, content, owner):
        if content.spans:
            copy_formatted_text(window_handle(owner), content)
        else:
            self.root.clipboard_clear()
            self.root.clipboard_append(content.text)

    def _run_engine(self):
        while (request := self.requests.get()) is not None:
            try:
                if request is IDLE_UNLOAD:
                    seconds = self.preferences.idle_minutes * 60
                    if (seconds and self.active_request is None and self.requests.empty()
                            and time.monotonic() - self.last_engine_activity >= seconds):
                        self.engine.unload()
                        self.events.put(("model_sleep", None))
                    self.events.put(("idle_unload_done", None))
                    continue
                if request is UNLOAD_MODEL:
                    self.engine.unload()
                    continue
                model_only = request in (LOAD_MODEL, RELOAD_MODEL)
                if not model_only and request.stop.is_set():
                    if request.cloud is None and not self.engine.is_ready():
                        self.events.put(("model_idle", None))
                    continue
                if not model_only and request.cloud is not None:
                    config = request.cloud
                    try:
                        backend = CloudBackend(config.base_url, config.model, config.api_key)
                    except ValueError as error:
                        self.events.put(("error", (request, str(error))))
                    else:
                        self._run_translation(request, backend)
                    continue
                if self.model_settings.backend == "cloud":
                    continue
                model_path = self.model_settings.model_path if model_only else request.model_path
                try:
                    self.engine.set_model(self._resolve_model_path(model_path))
                    if model_only or self.engine.needs_load():
                        self.events.put(("model_loading", None))
                        if not model_only and request.screenshot:
                            self.events.put(("capture_stage", (request, CAPTURE_LOADING)))
                    if request is RELOAD_MODEL:
                        self.engine.reload()
                    else:
                        self.engine.warm_up()
                except TranslationError as error:
                    if isinstance(error.__cause__, (FileNotFoundError, NotADirectoryError)):
                        path = self._resolve_model_path(model_path) or self.engine.directory / "model" / MODEL_FILE
                        if _model_file_missing(path):
                            self.events.put(("model_missing", path))
                            if not model_only:
                                self.events.put(("error", (request, MODEL_MISSING)))
                            continue
                    self._model_load_failed(request, str(error))
                    continue
                except OSError as error:
                    self._model_load_failed(request, f"无法启动本地模型。{error}")
                    continue
                self.events.put(("model_ready", None))
                if model_only or request.stop.is_set():
                    continue
                if request.screenshot:
                    self.events.put(("capture_stage", (request, TRANSLATING)))

                self._run_translation(request, self.engine)
            except TranslationCancelled:
                continue
            except Exception:
                if request is IDLE_UNLOAD:
                    self.events.put(("idle_unload_done", None))
                    self.events.put(("worker_error", "释放本地模型时发生异常，请重新加载模型后重试。"))
                elif request in (LOAD_MODEL, RELOAD_MODEL):
                    self.events.put(("model_failed", "模型加载发生异常，请重新加载模型后重试。"))
                elif request is UNLOAD_MODEL:
                    self.events.put(("worker_error", "释放本地模型时发生异常。"))
                else:
                    self.events.put(("error", (request, "翻译过程发生异常，请重试或重新加载模型。")))

    def _run_translation(self, request, backend):
        def progress(text, completed, total):
            request.pending_update = ("progress", text, completed, total)

        def partial(text):
            if not request.stop.is_set():
                request.pending_update = ("partial", text, 0, 0)

        try:
            translated = backend.translate_incrementally(
                request.content, request.target, on_progress=progress,
                on_partial=partial, on_segment=lambda source, result: request.segments.append((source, result)),
                cancelled=request.stop.is_set, glossary=None if request.kind == "word" else request.glossary,
                prompt_template=request.prompt_template,
            )
        except TranslationCancelled:
            return
        except TranslationError as error:
            message = str(error)
            if request.cloud is None and not self.engine.is_ready():
                self.events.put(("model_failed", message))
            self.events.put(("error", (request, message)))
        except Exception:
            self.events.put(("error", (request, "翻译过程发生异常，请重试或重新加载模型。")))
        else:
            self.events.put(("result", (request, translated)))

    def _model_load_failed(self, request, message):
        self.events.put(("model_failed", message))
        if request not in (LOAD_MODEL, RELOAD_MODEL):
            self.events.put(("error", (request, message)))

    def _pointer_selected(self, serial, source, position):
        if not self.screenshot_capture.active and self._source_editor is None and not self.popup.pinned:
            replace_pending(self.lookups, (serial, source, position))

    def _pointer_pressed(self, serial, position):
        self.latest_press = serial
        if not self.screenshot_capture.active:
            self.events.put(("pointer_press", (serial, position)))

    def _read_selections(self):
        try:
            with UIASelection() as reader:
                while (gesture := self.lookups.get()) is not None:
                    serial, source, position = gesture
                    time.sleep(0.05)  # The source control commits its selection on release.
                    if serial != self.latest_press:
                        continue
                    exclusions = self.interaction.shortcut_only
                    if exclusions and application_name(source) in exclusions:
                        continue
                    text = reader.read_rich(source, *position)
                    if not text and serial == self.latest_press:
                        time.sleep(0.12)  # A browser can start its accessibility provider on demand.
                        if serial == self.latest_press:
                            text = reader.read_rich(source, *position)
                    if text and serial == self.latest_press:
                        self.events.put(("pointer_selection", (serial, source, position, text)))
        except OSError:
            self.events.put(("pointer_unavailable", None))

    def _drain_events(self):
        c = self.colors
        if self.instance.consume_show():
            self.show_main()
        drain_deadline = time.monotonic() + 0.008
        while not self.events.empty() and time.monotonic() < drain_deadline:
            kind, data = self.events.get_nowait()
            if self._source_editor is not None and kind in (
                "pointer_press", "pointer_selection", "selection", "selection_error",
            ):
                continue
            if kind in ("speech_error", "worker_error"):
                self._status(data, c["error"])
                if self.popup.source is not None:
                    self.popup._status_line(data, color=c["error"])
            elif kind == "idle_unload_done":
                self.idle_unload_pending = False
            elif kind == "model_sleep":
                if self.model_settings.backend == "local" and self.active_request is None:
                    self._show_model_state("idle")
                    self._status("本地模型已按空闲设置释放，下次翻译自动加载。")
            elif kind == "tray_open":
                self.show_main()
            elif kind == "tray_exit":
                self.close()
                return
            elif kind == "tray_startup":
                self._refresh_startup()
                self._change_startup(not self.startup_enabled.get())
            elif kind == "pointer_press":
                self.pointer_serial, position = data
                if (not self.screenshot_capture.active and self.popup.source
                        and not self.popup.pinned and self.pointer_serial != self.popup.resize_press
                        and not self.popup.contains(position)):
                    self._dismiss_popup()
            elif kind == "pointer_selection":
                serial, source, position, text = data
                if (self.popup_enabled.get() and serial == self.pointer_serial
                        and not self.screenshot_capture.active and not self.popup.pinned
                        and source == USER32.GetForegroundWindow()):
                    self.popup.offer(text, source, position)
            elif kind == "screenshot":
                self._start_screenshot()
            elif kind == "pointer_unavailable":
                self.popup_enabled.set(False)
                self.settings_view.popup_toggle.state(["disabled"])
                self._toggle_popup()
                self._status(f"系统无法读取划词选区，仍可按 {self.interaction.selection.label} 翻译。", c["error"])
            elif kind == "selection":
                text, position = data
                self.source_selection = as_rich_text(text)
                self.source.delete("1.0", "end")
                self.source.insert("1.0", self.source_selection.text)
                self.source.edit_reset()
                self._show_near_pointer(position)
                self._submit(self.source_selection)
            elif kind == "selection_error":
                message, position = data
                if not self.popup.pinned:
                    self._dismiss_popup()
                self._show_near_pointer(position)
                self._status(message, c["error"])
            elif kind.startswith("model_") and self.model_settings.backend == "cloud":
                continue
            elif kind == "model_loading":
                self._show_model_state("loading")
            elif kind == "model_idle" and self.model_state == "loading":
                self._show_model_state("idle")
            elif kind == "model_ready":
                self._show_model_state("ready")
            elif kind == "model_missing" and data == self._selected_model():
                self._show_model_state("missing", MODEL_MISSING)
            elif kind == "model_failed":
                self._show_model_state("failed", data)
            elif kind == "capture_stage" and data[0] is self.active_request:
                self.popup.waiting(data[1])
            elif kind in ("partial", "progress", "result", "error") and data[0] is self.active_request:
                self._translation_event(kind, *data)
        self._queue_model_reload()
        self._check_idle_model()
        now = time.monotonic()
        request = self.active_request
        if request is not None and request.pending_update is not None and now >= self.next_stream_paint:
            update, request.pending_update = request.pending_update, None
            kind, text, completed, total = update
            self.next_stream_paint = now + 0.1
            self._translation_event(kind, request, text, completed, total)
        if now >= self.next_model_check:
            self.next_model_check = now + 0.5
            self._sync_theme()
            if self.model_state == "ready" and not self.idle_unload_pending and not self.engine.is_ready():
                self._show_model_state("failed", "本地模型已停止。可以重试加载。")
            else:
                self._update_model_name()
        if (self.popup.source and self.popup.dismiss_on_focus_loss and not self.popup.pinned
                and self._source_editor is None
                and self.popup._drag_start is None
                and USER32.GetForegroundWindow() not in (self.popup.source, self.popup.handle)):
            self._dismiss_popup()
        self.root.after(35, self._drain_events)

    def _translation_event(self, kind, request, text, completed=0, total=0):
        if kind in ("partial", "progress"):
            status = "正在生成译文…" if kind == "partial" else f"已完成 {completed} / {total} 段"
            if request.in_popup:
                self.popup.progress(text, status)
            else:
                self._set_result(text, preserve_view=True)
                self._status(status)
            return
        self.active_request = None
        request.pending_update = None
        self.last_engine_activity = time.monotonic()
        storage_warning = None
        if kind == "result":
            storage_warning = self._store_result(request, text)
            if not request.in_popup:
                self.completed_request = request
        if self.model_state == "ready":
            self._show_model_state("ready")
        if request.in_popup:
            self.popup.complete(text, error=kind == "error")
        else:
            self.cancel_button.pack_forget()
            if kind == "result":
                self._set_result(text, preserve_view=True)
                self._status("已使用缓存译文。" if request.cached else "")
            else:
                self._status(text, self.colors["error"])
        if storage_warning:
            self._status(storage_warning, self.colors["error"])
            if request.in_popup:
                self.popup._status_line(storage_warning, color=self.colors["error"])

    def _dismiss_popup(self):
        self._cancel_translation(in_popup=True, show_status=False)
        self.popup.dismiss()

    def _toggle_popup(self):
        self.pointer_serial = None
        self.latest_press = None
        if self.popup_enabled.get():
            try:
                self.mouse.start()
            except RuntimeError as error:
                self.popup_enabled.set(False)
                self._status(str(error), self.colors["error"])
        else:
            self.mouse.close()
            self._dismiss_popup()

    def close(self):
        self._save_window()
        if self._geometry_timer is not None:
            self.root.after_cancel(self._geometry_timer)
        self.speech.close()
        if self.history is not None:
            self.history.close()
        self.settings_view.model.cancel_connection_check()
        self._cancel_translation(show_status=False)
        self.screenshot_capture.close()
        self.tray.close()
        self.mouse.close()
        replace_pending(self.lookups, None)
        self.selection.close()
        self.requests.put_nowait(None)
        self.engine.close()
        self.root.destroy()


class ActionTooltip:
    def __init__(self, app):
        self.app = app
        self.pending = None
        self.window = tk.Toplevel(app.root)
        self.window.withdraw()
        self.window.overrideredirect(True)
        c, px = app.colors, app._px
        self.window.configure(
            bg=c["layer"], highlightbackground=c["border"], highlightthickness=1,
        )
        self.label = app.ui.label(self.window, "翻译", size=9, bg=c["layer"])
        self.label.pack(padx=px(8), pady=px(4))

    def attach(self, button, text="翻译"):
        button.bind("<Enter>", lambda _event: self._schedule(button, text), add="+")
        button.bind("<FocusIn>", lambda _event: self._schedule(button, text), add="+")
        for event in ("<Leave>", "<FocusOut>", "<ButtonPress>", "<Unmap>"):
            button.bind(event, lambda _event: self.hide(), add="+")

    def _schedule(self, button, text):
        self.hide()
        self.pending = self.window.after(600, self._show, button, text)

    def hide(self):
        if self.pending is not None:
            self.window.after_cancel(self.pending)
            self.pending = None
        if self.window.winfo_exists():
            self.window.withdraw()

    def _show(self, button, text):
        self.pending = None
        if not button.winfo_viewable():
            return
        self.label.configure(text=text() if callable(text) else text)
        x, y = button.winfo_rootx(), button.winfo_rooty()
        monitor = monitor_at((x, y))
        if monitor is not None:
            self.label.configure(font=(self.app.ui.font, monitor.font_pixels(9)))
            self.label.pack_configure(padx=monitor.px(8), pady=monitor.px(4))
        self.window.update_idletasks()
        width, height = self.window.winfo_reqwidth(), self.window.winfo_reqheight()
        work = monitor.work if monitor else None
        gap = monitor.px(5) if monitor else self.app._px(5)
        left, top = x + (button.winfo_width() - width) // 2, y + button.winfo_height() + gap
        if work is not None:
            left = min(max(work.left, left), work.right - width)
            if top + height > work.bottom:
                top = y - height - gap
        self.window.geometry(f"{width}x{height}+{left}+{top}")
        handle = window_handle(self.window)
        style = USER32.GetWindowLongPtrW(handle, GWL_EXSTYLE)
        USER32.SetWindowLongPtrW(handle, GWL_EXSTYLE, style | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW)
        self.window.deiconify()
        USER32.SetWindowPos(window_handle(self.window), HWND_TOPMOST, left, top, width, height, SWP_NOACTIVATE)


class SelectionPopup:
    def __init__(self, app):
        self.app = app
        self.source = None
        self.selection = RichText("")
        self.result = RichText("")
        self.request = None
        self.displayed = RichText("")
        self.pinned = False
        self.dismiss_on_focus_loss = True
        self.position = (0, 0)
        self.monitor = None
        self.dpi = round(app.dpi_scale * 96)
        self.display_key = None
        self._capture_waiting = False
        self._capture_heading = "截屏翻译"
        self._capture_above = None
        self._placed = self._destination = None
        self._resize_timer = None
        self._manual_bounds = None
        self._drag_start = None
        self.resize_press = None
        self.result_font = font.Font(app.root, family=app._result_family(), size=self._font_pixels(app.display.font_size))
        c = app.colors
        self.window = tk.Toplevel(app.root)
        self.window.withdraw()
        self.window.title("划词翻译浮窗")
        self.window.overrideredirect(True)
        self.window.attributes("-topmost", True)
        self.window.configure(bg=c["surface"])
        self.window.bind("<Escape>", lambda _event: self._close())
        self.window.bind("<Destroy>", self._stop_resize_on_destroy, add="+")
        self.window.bind("<Unmap>", self._end_drag_on_unmap, add="+")
        self.button = app.translate_icons.button(self.window, self._translate, app.display.button_size)
        app.tooltip.attach(self.button)

        px = app._px
        self.card = tk.Frame(
            self.window, bg=c["surface"], highlightbackground=c["border"],
            highlightthickness=px(1),
        )
        self.toolbar = tk.Frame(self.card, bg=c["layer"])
        self.toolbar.pack(fill="x", padx=px(1), pady=px(1))
        self.title = app.ui.label(self.toolbar, "译文", size=10, bold=True, bg=c["layer"])
        self.close_button = app.ui.button(
            self.toolbar, "关闭", self._close, primary=False, compact=True, icon="close", icon_only=True,
        )
        self.close_button.pack(side="right", padx=(px(5), px(6)), pady=px(4))
        self.copy_button = app.ui.button(
            self.toolbar, "复制", self._copy, primary=False, compact=True, icon="copy",
        )
        self.copy_button.pack(side="right", pady=px(4))
        self.pin_button = app.ui.button(self.toolbar, "固定", self._toggle_pin, primary=False, compact=True)
        self.pin_button.pack(side="right", pady=px(4))
        self.original_button = app.ui.button(self.toolbar, "原文", self._toggle_original, primary=False, compact=True)
        self.original_button.pack(side="right", pady=px(4))
        self.actions = (self.close_button, self.copy_button, self.pin_button, self.original_button)
        self.title.pack(side="left", padx=(px(12), 0), pady=px(7))

        self.content, self.text, self.scrollbar = self._text_body(self.card, c["surface"])
        self.content.pack(fill="both", expand=True, padx=(px(12), px(5)), pady=px(9))
        self._text_color = c["ink"]
        self._text_animation = Animation(self.text)
        self.activity = CaptureActivity(self.content, c, app.ui.font, motion=app.ui.motion)
        self.original = tk.Frame(self.card, bg=c["layer"])
        self.original_label = app.ui.label(self.original, "原文", size=9, bg=c["layer"], color=c["muted"])
        self.original_label.pack(anchor="w")
        self.original_body, self.original_text, self.original_scrollbar = self._text_body(self.original, c["layer"])
        self.original_body.pack(fill="x")
        self.status_row = tk.Frame(self.card, bg=c["surface"])
        self.status_label = app.ui.label(self.status_row, "", size=9, bg=c["surface"], color=c["muted"])
        self.status_label.configure(anchor="w", justify="left")
        self.status_label.pack(side="left", fill="x", expand=True)
        self.cancel_button = app.ui.button(
            self.status_row, "取消翻译", lambda: app._cancel_translation(in_popup=True), primary=False, compact=True,
        )
        self.tools = tk.Frame(self.card, bg=c["surface"])
        self.edit_source_button = app.ui.button(
            self.tools, "校正原文", lambda: app._open_source_editor(self.selection.text, popup=self),
            primary=False, compact=True,
        )
        self.word_button = app.ui.button(
            self.tools, "词卡", lambda: app._submit(self.selection, in_popup=True, kind="word"),
            primary=False, compact=True,
        )
        self.read_button = app.ui.button(
            self.tools, "段落对照", lambda: app._read_aligned(self.request), primary=False, compact=True,
        )
        self.favourite_button = app.ui.button(
            self.tools, "收藏", lambda: app._favourite(self.request), primary=False, compact=True,
        )
        self.speech_button = app.ui.button(
            self.tools, "朗读", lambda: app.speech.toggle(self.selection.text), primary=False, compact=True,
        )
        app.tooltip.attach(self.speech_button, "朗读原文 · 再次点击停止")
        self.tool_buttons = (self.edit_source_button, self.word_button, self.read_button,
                             self.favourite_button, self.speech_button)
        self.resize_footer = tk.Frame(self.card, bg=c["surface"], height=px(14))
        self.resize_footer.pack_propagate(False)
        self.resize_grip = self._make_grip(self.resize_footer, leading=False)
        self.resize_grip.pack(side="right")
        self.resize_grip_start = self._make_grip(self.toolbar, leading=True)

    def _text_body(self, parent, background):
        c = self.app.colors
        body = tk.Frame(parent, bg=background, width=self._px(312), height=self._px(46))
        body.pack_propagate(False)
        scrollbar = ttk.Scrollbar(body, orient="vertical", style="Win.Vertical.TScrollbar")
        widget = tk.Text(
            body, font=self.result_font, width=4, height=1, wrap="word",
            bg=background, fg=c["ink"], relief="flat", highlightthickness=0,
            selectbackground=c["selection"], selectforeground=c["selection_ink"],
            padx=0, pady=0, state="disabled",
        )
        widget.pack(side="left", fill="both", expand=True)
        scrollbar.configure(command=widget.yview)

        def update_scrollbar(first, last):
            scrollbar.set(first, last)
            if self._manual_bounds is not None:
                if float(first) > 0 or float(last) < 1:
                    scrollbar.place(relx=1, relheight=1, anchor="ne", width=self._px(10))
                else:
                    scrollbar.place_forget()

        widget.configure(yscrollcommand=update_scrollbar)
        return body, widget, scrollbar

    def _make_grip(self, parent, *, leading):
        grip = tk.Canvas(
            parent, bg=parent.cget("bg"), highlightthickness=0, borderwidth=0,
            takefocus=False, cursor="size_nw_se",
        )
        grip.bind("<ButtonPress-1>", lambda event: self._begin_drag(event, leading=leading))
        grip.bind("<B1-Motion>", self._drag_resize)
        grip.bind("<ButtonRelease-1>", self._finish_drag)
        return grip

    def _draw_grips(self):
        size = self._px(14)
        self.resize_footer.configure(height=size)
        for grip, leading in ((self.resize_grip, False), (self.resize_grip_start, True)):
            grip.configure(width=size, height=size)
            grip.delete("all")
            for length in (4, 8):
                start, end = self._px(length), size - self._px(3)
                if leading:
                    points = (self._px(3), start + self._px(3), start + self._px(3), self._px(3))
                else:
                    points = (end - start, end, end, end - start)
                grip.create_line(*points, fill=self.app.colors["muted"], width=max(1, self._px(1)))

    def _show_grips(self, visible):
        if visible:
            self.resize_footer.pack(side="bottom", fill="x", before=self.toolbar)
            self.resize_grip_start.place(x=self._px(2), y=self._px(2))
        else:
            self.resize_footer.pack_forget()
            self.resize_grip_start.place_forget()
        self.title.pack_configure(padx=(self._px(19 if visible else 10), 0))

    def _begin_drag(self, event, *, leading):
        if not self.result.text or self._placed is None:
            return "break"
        self._stop_resize()
        self.resize_press = self.app.latest_press
        self._drag_start = (event.x_root, event.y_root, self._placed, leading)
        return "break"

    def _drag_resize(self, event):
        if self._drag_start is None:
            return "break"
        x, y, initial, leading = self._drag_start
        dx, dy = event.x_root - x, event.y_root - y
        if self._manual_bounds is None and dx == dy == 0:
            return "break"
        left, top, width, height = initial
        right, bottom = left + width, top + height
        min_width, min_height = min(width, self._px(284)), min(height, self._px(100))
        work = self.monitor.work if self.monitor else None
        gap = self._px(10)
        if leading:
            left = min(left + dx, right - min_width)
            top = min(top + dy, bottom - min_height)
            if work is not None:
                left = max(work.left + gap, left)
                top = max(work.top + gap, top)
        else:
            right = max(left + min_width, right + dx)
            bottom = max(top + min_height, bottom + dy)
            if work is not None:
                right = min(work.right - gap, right)
                bottom = min(work.bottom - gap, bottom)
        bounds = (left, top, right - left, bottom - top)
        if bounds != self._manual_bounds:
            self._manual_bounds = bounds
            self._layout_manual()
        return "break"

    def _finish_drag(self, event):
        self._drag_resize(event)
        self._drag_start = None
        return "break"

    def _end_drag_on_unmap(self, event):
        if event.widget is self.window:
            self._drag_start = None

    def _layout_manual(self):
        _, _, width, height = self._manual_bounds
        self.content.configure(height=self._px(20))
        self.original_body.configure(height=min(self._px(104), height // 4))
        self.status_label.configure(wraplength=max(self._px(70), width - self._px(106)))
        for text, scrollbar in ((self.text, self.scrollbar), (self.original_text, self.original_scrollbar)):
            if scrollbar.winfo_manager() == "pack":
                scrollbar.pack_forget()
            text.pack_configure(padx=(0, self._px(10)))
        if self.window.state() == "withdrawn":
            self._show()
        elif self._manual_bounds != self._placed:
            self._place(self._manual_bounds)

    def _px(self, logical):
        return round(logical * self.dpi / 96)

    def _font_pixels(self, points):
        return -max(1, round(points * self.dpi / 72))

    def _apply_display(self):
        self.monitor = monitor_at(self.position)
        self.dpi = self.monitor.dpi if self.monitor else round(self.app.dpi_scale * 96)
        display = self.app.display
        family = self.app._result_family()
        key = (self.dpi, family, display.font_size, display.button_size)
        if key == self.display_key:
            return
        self.display_key = key
        px = self._px
        namespace = self.app.ui.popup_theme(self.dpi)
        style = f"Compact.{namespace}.Quiet.TButton"
        self.app.translate_icons.resize(self.button, display.button_size, dpi=self.dpi)
        self.result_font.configure(family=family, size=self._font_pixels(display.font_size))
        self.card.configure(highlightthickness=max(1, px(1)))
        self.toolbar.pack_configure(padx=px(1), pady=px(1))
        self.title.configure(font=(self.app.ui.font, self._font_pixels(10), "bold"))
        self.title.pack_configure(padx=(px(10), 0), pady=px(5))
        for button in (*self.actions, *self.tool_buttons):
            button.configure(style=style)
        self.app.ui.set_button_icon(self.close_button, "close", only=True, dpi=self.dpi)
        self.app.ui.set_button_icon(self.copy_button, "copy", dpi=self.dpi)
        if self.close_button.winfo_manager():
            self._show_actions(True)
        self.cancel_button.configure(style=style)
        self.activity.set_dpi(self.dpi)
        self._draw_grips()
        if self._capture_waiting:
            self.toolbar.configure(height=px(36))
            self.content.configure(height=px(52))
        self.status_label.configure(font=(self.app.ui.font, self._font_pixels(9)))
        self.original_label.configure(font=(self.app.ui.font, self._font_pixels(9)))
        self.original_label.pack_configure(padx=px(6), pady=(px(3), px(2)))
        self.content.pack_configure(padx=(px(11), px(7)), pady=px(7))
        self.original_body.pack_configure(padx=px(6), pady=(0, px(5)))
        for scrollbar in (self.scrollbar, self.original_scrollbar):
            scrollbar.configure(style=f"{namespace}.Vertical.TScrollbar")

    @property
    def handle(self):
        return window_handle(self.window)

    def contains(self, position):
        bounds = wintypes.RECT()
        if not self.source or not USER32.GetWindowRect(self.handle, ctypes.byref(bounds)):
            return False
        x, y = position
        return bounds.left <= x < bounds.right and bounds.top <= y < bounds.bottom

    def prepare(self, text, source, position, *, dismiss_on_focus_loss=True):
        self.dismiss()
        self.selection = as_rich_text(text)
        self.source = source
        self.dismiss_on_focus_loss = dismiss_on_focus_loss
        self.position = position
        self._apply_display()

    def offer(self, text, source, position, *, dismiss_on_focus_loss=True):
        self.prepare(text, source, position, dismiss_on_focus_loss=dismiss_on_focus_loss)
        self.button.pack()
        self._show()

    def _close(self):
        if self is self.app.popup:
            self.app._dismiss_popup()

    def _translate(self):
        if self.selection.text:
            self.app._submit(self.selection, in_popup=True)

    def _show_actions(self, visible):
        for button in self.actions:
            if visible:
                padding = (self._px(4), self._px(5)) if button is self.close_button else (self._px(3), 0)
                button.pack(side="right", padx=padding, pady=self._px(3), before=self.title)
            else:
                button.pack_forget()

    def recognizing(self):
        self._wait_for_capture(CAPTURE_RECOGNIZING, cancellable=False)

    def _wait_for_capture(self, message, *, cancellable):
        first = not self._capture_waiting
        self._capture_waiting = True
        self.title.configure(text="截屏翻译")
        self._show_actions(cancellable)
        self.cancel_button.state(["!disabled"] if cancellable else ["disabled"])
        if first:
            self.toolbar.configure(height=self._px(36))
            self.toolbar.pack_propagate(False)
            self.content.configure(width=self._content_width(), height=self._px(52))
            self.card.pack(fill="both", expand=True)
            self._status_line("", running=True)
            self.activity.show()
        self.waiting(message)
        if first:
            self._show()

    def _finish_capture_wait(self):
        if not self._capture_waiting:
            return False
        self._capture_waiting = False
        self.activity.hide()
        self.toolbar.pack_propagate(True)
        self.title.configure(text=self._capture_heading)
        return True

    def start(self, language, *, message=TRANSLATING, show_activity=False):
        self.result = RichText("")
        self.tools.pack_forget()
        self._show_grips(False)
        self.button.pack_forget()
        self._capture_heading = f"译文 · {language}" if self.selection.text else language
        self.copy_button.configure(text="复制")
        self.copy_button.state(["disabled"])
        self.original_button.state(["!disabled"] if self.selection.text else ["disabled"])
        if show_activity:
            self._wait_for_capture(message, cancellable=True)
            return
        self._finish_capture_wait()
        self.title.configure(text=self._capture_heading)
        self._show_actions(True)
        self.cancel_button.state(["!disabled"])
        self.card.pack(fill="both", expand=True)
        self._status_line("", running=True)
        self._text(message, self.app.colors["muted"])

    def waiting(self, message):
        if self._capture_waiting:
            self.displayed = RichText(message)
            self.activity.present(message)

    def complete(self, text, *, error):
        animate = self._finish_capture_wait()
        if error:
            if self.result.text:
                self._status_line(text, color=self.app.colors["error"])
                self._fit_result()
            else:
                self._status_line("")
                self._text(text, self.app.colors["error"], animate=animate)
            return
        self._status_line("")
        self._set_translation(text, animate=animate)
        self._refresh_tools()
        self._fit_result()

    def _refresh_tools(self):
        for button in self.tool_buttons:
            button.pack_forget()
        buttons = [self.favourite_button, self.speech_button]
        if self.request is not None and self.request.screenshot:
            buttons.insert(0, self.edit_source_button)
        if is_word(self.selection.text):
            buttons.insert(0, self.word_button)
        if self.request is not None and self.request.segments:
            buttons.insert(0, self.read_button)
        for button in buttons:
            button.pack(side="left", padx=(0, self._px(5)), pady=self._px(4))
        self.tools.pack(side="bottom", fill="x", after=self.resize_footer, padx=self._px(10))

    def progress(self, text, status):
        animate = self._finish_capture_wait()
        self._status_line(status, running=True)
        self._set_translation(text, animate=animate)

    def cancel(self):
        animate = self._finish_capture_wait()
        self._status_line("已取消翻译。" if self.result.text else "")
        if self.result.text:
            self._fit_result()
        else:
            self._text("已取消翻译。", self.app.colors["muted"], animate=animate)

    def capture_error(self, message):
        self._status_line(message, running=bool(self.cancel_button.winfo_manager()), color=self.app.colors["error"])
        self._fit_result()

    def _set_translation(self, text, *, animate=False):
        preserve_view = bool(self.result.text)
        self.result = as_rich_text(text)
        self.copy_button.state(["!disabled"] if self.result.text else ["disabled"])
        self._show_grips(bool(self.result.text))
        self._text(self.result, self.app.colors["ink"], preserve_view=preserve_view, animate=animate)

    def _status_line(self, message, *, running=False, color=None):
        self.status_label.configure(text=message, fg=color or self.app.colors["muted"])
        if running:
            self.cancel_button.pack(side="right", padx=(self._px(4), 0))
        else:
            self.cancel_button.pack_forget()
        if running or message:
            self.status_row.pack(fill="x", padx=(self._px(11), self._px(7)), pady=(0, self._px(6)))
        else:
            self.status_row.pack_forget()

    def _toggle_pin(self):
        self.pinned = not self.pinned
        self.pin_button.configure(text="取消固定" if self.pinned else "固定")
        if not self.pinned:
            # A pin may have outlived its original source window.
            self.source = USER32.GetForegroundWindow() or self.source
        self._fit_result()

    def _toggle_original(self):
        if self.original.winfo_manager():
            self.original.pack_forget()
            self.original_button.configure(text="原文")
        elif self.selection.text:
            self.original_button.configure(text="隐藏原文")
            self.original.pack(fill="x", after=self.content, padx=(self._px(5), self._px(5)), pady=(0, self._px(7)))
            set_result_text(self.original_text, self.selection, self._px(4))
        self._fit_result()

    def refresh_display(self):
        if self.source is None:
            return
        self._apply_display()
        if self.card.winfo_manager():
            if self.original.winfo_manager():
                set_result_text(self.original_text, self.selection, self._px(4))
            self._text(self.displayed, self._text_color, preserve_view=True)
        else:
            self._show()

    def refresh_theme(self, previous):
        colors = self.app.colors
        role = next((key for key in ("ink", "muted", "error") if previous[key] == self._text_color), "ink")
        self._text_color = colors[role]
        self._text_animation.cancel()
        self.text.configure(fg=self._text_color)
        self.activity.refresh_theme(colors)
        self._draw_grips()

    def _text(self, text, color, *, preserve_view=False, animate=False):
        view = self.text.index("@0,0") if preserve_view else "1.0"
        self.displayed = as_rich_text(text)
        if animate or color != self._text_color:
            self._text_color = color
            if self.app.ui.motion and self.text.winfo_ismapped():
                self._text_animation.start(self._reveal_text, duration=155)
            else:
                self._text_animation.cancel()
                self.text.configure(fg=color)
        set_result_text(self.text, self.displayed, self._px(self.app.display.spacing), translation=True)
        self._fit_result(view, animate=animate)

    def _reveal_text(self, phase):
        color = mix_color(self.app.colors["surface"], self._text_color, 0.62 + 0.38 * phase)
        self.text.configure(fg=color)

    def _content_width(self):
        width = self._px(312)
        if self.monitor is not None:
            work = self.monitor.work
            width = min(width, max(self._px(120), work.right - work.left - self._px(42)))
        return width

    def _fit_result(self, result_view=None, *, animate=False):
        if self.app.screenshot_had_pin and self is self.app.popup:
            return
        if self._manual_bounds is not None:
            self._layout_manual()
            if result_view is not None:
                self.window.update_idletasks()
                self.text.yview(result_view)
            return
        px = self._px
        width, limit, original_limit = self._content_width(), px(224), px(104)
        if self.monitor is not None:
            work = self.monitor.work
            available = work.bottom - work.top - px(108)
            if self.original.winfo_manager():
                original_limit = min(original_limit, max(px(34), available // 3))
                available -= original_limit
            limit = min(limit, max(px(48), available))

        bodies = []
        if self._capture_waiting:
            self.content.configure(width=width, height=px(52))
        else:
            bodies.append((self.content, self.text, self.scrollbar, width, limit, result_view or self.text.index("@0,0")))
        if self.original.winfo_manager():
            bodies.append((self.original_body, self.original_text, self.original_scrollbar, width - px(4),
                           original_limit, self.original_text.index("@0,0")))
        self.status_label.configure(wraplength=max(px(70), width - px(82) if self.cancel_button.winfo_manager() else width))
        needs_layout = False
        for frame, text, scrollbar, body_width, cap, _ in bodies:
            frame.configure(width=body_width)
            if text.winfo_width() <= 1 or not text.winfo_ismapped():
                frame.configure(height=min(self.result_font.metrics("linespace"), cap))
                needs_layout = True
        if needs_layout:
            # Newly created text widgets need an initial width before Tk can count wrapped lines.
            self._show()
        self.window.update_idletasks()
        for frame, text, scrollbar, _, cap, _ in bodies:
            height, overflow = popup_text_height(text, cap)
            if overflow != bool(scrollbar.winfo_manager()):
                if overflow:
                    scrollbar.pack(side="right", fill="y", before=text)
                else:
                    scrollbar.pack_forget()
                self.window.update_idletasks()
                height, _ = popup_text_height(text, cap)
            frame.configure(height=height)
        self._show(animate=animate)
        self.window.update_idletasks()
        for _, text, _, _, _, view in bodies:
            text.yview(view)

    def _copy(self):
        if self.result.text:
            try:
                self.app._copy_result(self.result, self.window)
            except (OSError, tk.TclError):
                self.copy_button.configure(text="重试复制")
            else:
                self.copy_button.configure(text="已复制")

    def _show(self, *, animate=False):
        self.window.update_idletasks()
        bounds = self._manual_bounds or self._automatic_bounds()
        x, y, width, height = bounds
        if self.window.state() == "withdrawn":
            self._stop_resize()
            self.window.geometry(f"{width}x{height}+{x}+{y}")
            handle = self.handle
            style = USER32.GetWindowLongPtrW(handle, GWL_EXSTYLE)
            USER32.SetWindowLongPtrW(handle, GWL_EXSTYLE, (style | WS_EX_NOACTIVATE) & ~WS_EX_TOOLWINDOW)
            self.window.deiconify()
            self._place(bounds)
            self.app.ui.decorate(self.window, compact=True)
        elif bounds != self._destination:
            animate = self._manual_bounds is None and self.app.ui.motion and (animate or self._resize_timer is not None)
            self._stop_resize()
            if bounds != self._placed:
                if animate and self._placed is not None:
                    self._destination = bounds
                    self._resize_timer = self.window.after(
                        FRAME_MS, self._resize_step, self._placed, bounds, time.monotonic(),
                    )
                else:
                    self._place(bounds)

    def _automatic_bounds(self):
        width, height = self.window.winfo_reqwidth(), self.window.winfo_reqheight()
        x, y = self.position
        work = self.monitor.work if self.monitor else None
        x += self._px(14)
        y += self._px(16)
        if work is not None:
            gap = self._px(10)
            x = min(max(work.left + gap, x), max(work.left, work.right - width - gap))
            overflow = y + height + gap > work.bottom
            if self._capture_waiting and self._capture_above is None:
                self._capture_above = overflow
            above = overflow if self._capture_above is None else self._capture_above
            if above:
                y = self.position[1] - height - gap
            y = min(max(work.top + gap, y), max(work.top, work.bottom - height - gap))
        return x, y, width, height

    def _place(self, bounds):
        USER32.SetWindowPos(self.handle, HWND_TOPMOST, *bounds, SWP_NOACTIVATE)
        self._placed = bounds

    def _resize_step(self, start, destination, started):
        self._resize_timer = None
        if self.window.state() == "withdrawn":
            self._destination = None
            return
        elapsed = min(1.0, (time.monotonic() - started) / 0.16)
        eased = 1 - (1 - elapsed) ** 3
        bounds = tuple(round(a + (b - a) * eased) for a, b in zip(start, destination, strict=True))
        if bounds != self._placed:
            self._place(bounds)
        if elapsed < 1:
            self._resize_timer = self.window.after(FRAME_MS, self._resize_step, start, destination, started)
        else:
            self._destination = None

    def _stop_resize(self):
        if self._resize_timer is not None:
            self.window.after_cancel(self._resize_timer)
            self._resize_timer = None
        self._destination = None

    def _stop_resize_on_destroy(self, event):
        if event.widget is self.window:
            self._stop_resize()

    def dismiss(self):
        if self.source is None:
            return
        self.source = None
        self.selection = RichText("")
        self.result = RichText("")
        self.request = None
        self.tools.pack_forget()
        self.displayed = RichText("")
        self.pinned = False
        self.pin_button.configure(text="固定")
        self.original_button.configure(text="原文")
        self.original.pack_forget()
        self._status_line("")
        self._finish_capture_wait()
        self._stop_resize()
        self._text_animation.cancel()
        self._text_color = self.app.colors["ink"]
        self.text.configure(fg=self._text_color)
        self._capture_above = None
        self._placed = None
        self._drag_start = self._manual_bounds = self.resize_press = None
        self._show_grips(False)
        for text, scrollbar in ((self.text, self.scrollbar), (self.original_text, self.original_scrollbar)):
            scrollbar.place_forget()
            text.pack_configure(padx=0)
        self.window.withdraw()
        self.button.pack_forget()
        self.card.pack_forget()


def main():
    if "--migrate-startup" in sys.argv[1:] or "--remove-startup" in sys.argv[1:]:
        startup = StartupRegistration()
        try:
            if "--migrate-startup" in sys.argv[1:]:
                startup.migrate_legacy(installed=True)
            else:
                startup.set_enabled(False)
        except OSError:
            sys.exit(1)
        return
    background = "--background" in sys.argv[1:]
    try:
        ctypes.windll.shcore.SetProcessDpiAwareness(2)
    except (AttributeError, OSError):
        pass
    instance = SingleInstance()
    try:
        if not instance.is_primary:
            if not background:
                instance.notify()
            return
        root = tk.Tk()
        root.withdraw()
        TranslatorApp(root, LocalEngine(app_directory()), instance, background=background)
        root.mainloop()
    finally:
        instance.close()


if __name__ == "__main__":
    main()

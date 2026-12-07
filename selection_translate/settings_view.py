"""Settings navigation and section layout for the main window."""

import tkinter as tk
from tkinter import ttk

from about_settings import build_about_content
from interaction_settings import open_interaction_dialog
from motion import PageReveal
from settings_display_panel import DisplaySettingsPanel
from settings_model_panel import ModelSettingsPanel
from settings_widgets import settings_card, settings_label


_SECTIONS = (
    ("model", "模型与提示词", "model", "选择翻译引擎，管理提示词和术语。"),
    ("display", "显示与排版", "type", "适用于主窗口和译文浮窗，修改后即时生效。"),
    ("interaction", "快捷键与启动", "keyboard", "管理划词、截屏和 Windows 登录后的启动行为。"),
    ("data", "记录与资源", "history", "管理本地记录、翻译缓存和后台模型占用。"),
    ("about", "关于", "info", ""),
)


class SettingsPane(tk.Frame):
    def __init__(self, parent, app):
        super().__init__(parent, bg=app.colors["base"])
        self.px = app._px
        px = self.px
        self.canvas = tk.Canvas(self, bg=app.colors["base"], highlightthickness=0, yscrollincrement=1)
        self.canvas.pack(fill="both", expand=True)
        self.scrollbar = ttk.Scrollbar(self, orient="vertical", command=self.canvas.yview)
        self.canvas.configure(yscrollcommand=self.scrollbar.set)
        self.content = tk.Frame(self.canvas, bg=app.colors["base"], padx=px(22), pady=px(17))
        self.item = self.canvas.create_window(0, 0, window=self.content, anchor="n")
        self.canvas.bind("<Configure>", self._resize)
        self.content.bind("<Configure>", self._resize)
        self.wheel_tag = f"SettingsWheel:{self}"
        self.bind_class(self.wheel_tag, "<MouseWheel>", self._wheel)

    def bind_wheel(self, widget):
        # Run before the default combobox and text handlers can consume the wheel.
        widget.bindtags((self.wheel_tag, *widget.bindtags()))
        for child in widget.winfo_children():
            self.bind_wheel(child)

    def _resize(self, _event):
        canvas, px = self.canvas, self.px
        width, height = canvas.winfo_width(), canvas.winfo_height()
        canvas.coords(self.item, width // 2, 0)
        content_width = min(width, px(1010))
        if int(canvas.itemcget(self.item, "width")) != content_width:
            canvas.itemconfigure(self.item, width=content_width)
        content_height = self.content.winfo_reqheight()
        canvas.configure(scrollregion=(0, 0, width, max(height, content_height)))
        if content_height <= height:
            self.scrollbar.place_forget()
            canvas.yview_moveto(0)
        elif not self.scrollbar.winfo_manager():
            # Keep the scrollbar in the gutter to preserve the content width.
            self.scrollbar.place(relx=1, x=-px(4), y=px(6), anchor="ne",
                                 width=px(11), relheight=1, height=-px(12))
            self.scrollbar.lift()

    def _wheel(self, event):
        if self.content.winfo_reqheight() > self.canvas.winfo_height():
            distance = round(-event.delta * self.px(40) / 120)
            self.canvas.yview_scroll(distance, "units")
        return "break"

    def destroy(self):
        self.unbind_class(self.wheel_tag, "<MouseWheel>")
        super().destroy()


class SettingsView(tk.Frame):
    def __init__(self, parent, app, render_text):
        super().__init__(parent, bg=app.colors["base"])
        self.app = app
        px, c, ui = app._px, app.colors, app.ui
        rail = tk.Frame(self, bg=c["chrome"], width=px(182), padx=px(12), pady=px(12))
        rail.pack(side="left", fill="y")
        rail.pack_propagate(False)
        self.back_button = ttk.Button(rail, style="Settings.Nav.TButton", text="返回翻译",
                                      command=lambda: app._show_view(False), compound="left", cursor="hand2")
        self.back_button.pack(fill="x")
        self._line(rail).pack(fill="x", pady=(px(9), px(14)), padx=px(7))
        ui.label(rail, "设置", size=15, bold=True, bg=c["chrome"]).pack(anchor="w", padx=px(9), pady=(0, px(12)))
        self.exit_button = ttk.Button(rail, style="Settings.Nav.TButton", text="退出应用",
                                      command=app.close, compound="left", cursor="hand2")
        self.exit_button.pack(side="bottom", fill="x")
        self._line(rail).pack(side="bottom", fill="x", pady=(0, px(6)), padx=px(7))
        tk.Frame(self, width=max(1, px(1)), bg=c["border"]).pack(side="left", fill="y")

        host = tk.Frame(self, bg=c["base"])
        host.pack(side="left", fill="both", expand=True)
        self.reveal = PageReveal(host, distance=px(4), enabled=ui.motion)
        self.section = tk.StringVar(self, "model")
        self.panes = {}
        self.navigation = {}
        for key, title, icon, description in _SECTIONS:
            button = ttk.Radiobutton(
                rail, text=title, variable=self.section, value=key, style="Settings.Nav.TRadiobutton",
                command=lambda name=key: self.select(name), compound="left", cursor="hand2",
            )
            button.pack(fill="x", pady=(0, px(3)))
            self.navigation[key] = button
            pane = self.panes[key] = SettingsPane(host, app)
            content = pane.content
            settings_label(content, app, title, size=21, bold=True).pack(anchor="w")
            if description:
                settings_label(content, app, description, size=9, muted=True).pack(anchor="w", pady=(px(4), 0))
            self._line(content).pack(fill="x", pady=(px(12), px(13)))
            if key == "model":
                self.model = ModelSettingsPanel(content, app)
                self.model.pack(fill="x")
            elif key == "display":
                self.display = DisplaySettingsPanel(content, app, render_text)
                self.display.pack(fill="x")
            elif key == "interaction":
                self._build_interaction(content)
            elif key == "data":
                self._build_data(content)
            else:
                build_about_content(content, app)
            pane.bind_wheel(pane.canvas)
        self.refresh_navigation()
        self.select("model", animate=False)

    def _line(self, parent):
        return tk.Frame(parent, bg=self.app.colors["border"], height=max(1, self.app._px(1)))

    def select(self, section, *, animate=True):
        pane = self.panes[section]
        if self.reveal.page is self.panes["model"] and pane is not self.reveal.page:
            self.model.cancel_connection_check()
        self.section.set(section)
        self.reveal.show(pane, animate=animate)

    def refresh_navigation(self):
        px, c, icons = self.app._px, self.app.colors, self.app.ui.icons
        buttons = [(self.back_button, "back"), (self.exit_button, "exit")]
        buttons.extend((self.navigation[key], icon) for key, _, icon, _ in _SECTIONS)
        for button, icon in buttons:
            normal = icons.image(icon, px(16), c["ink"], canvas_size=(px(24), px(16)))
            selected = icons.image(icon, px(16), c["settings_selected_ink"], canvas_size=(px(24), px(16)))
            button.configure(image=(normal, "selected", selected))

    def refresh_theme(self):
        self.refresh_navigation()
        self.model.refresh_theme()

    def _build_interaction(self, parent):
        app, px, c = self.app, self.app._px, self.app.colors
        shortcuts = settings_card(parent, app)
        shortcuts.pack(fill="x", pady=(0, px(10)))
        settings_label(shortcuts, app, "快捷键与应用规则", bold=True, card=True).grid(row=0, column=0, sticky="w")
        app.ui.button(shortcuts, "编辑规则", lambda: open_interaction_dialog(app),
                      primary=False).grid(row=0, column=1, rowspan=2, sticky="e", padx=(px(10), 0))
        self.shortcut_summary = settings_label(shortcuts, app, "", size=9, muted=True, card=True)
        self.shortcut_summary.grid(row=1, column=0, sticky="w", pady=(px(5), 0))
        shortcuts.columnconfigure(0, weight=1)
        self.refresh_shortcuts()

        options = settings_card(parent, app)
        options.pack(fill="x")
        self.popup_toggle = self._switch_row(
            options, "划词浮窗", "在选区旁显示翻译按钮。", app.popup_enabled, app._change_popup_preference,
        )
        divider = self._line(options)
        divider.pack(fill="x", pady=px(10))
        self._switch_row(options, "开机自动启动", "登录 Windows 后在通知区域运行。",
                         app.startup_enabled, app._change_startup)
        self.tray_hint = app.ui.label(parent, "关闭窗口后，应用会继续在通知区域运行。",
                                      color=c["muted"], size=9)
        self.tray_hint.pack(anchor="w", pady=(px(11), 0))

    def _build_data(self, parent):
        app, px = self.app, self.app._px
        card = settings_card(parent, app)
        card.pack(fill="x", pady=(0, px(12)))
        self.history_enabled = tk.BooleanVar(self, app.preferences.history_enabled)
        self.cache_enabled = tk.BooleanVar(self, app.preferences.cache_enabled)

        def save_toggle(name, variable):
            if not app.update_preferences(**{name: variable.get()}):
                variable.set(getattr(app.preferences, name))

        self._switch_row(card, "自动保存历史", "在本机保存原文和译文，可搜索、收藏或导出。",
                         self.history_enabled, lambda: save_toggle("history_enabled", self.history_enabled))
        self._line(card).pack(fill="x", pady=px(10))
        self._switch_row(card, "复用翻译缓存", "相同内容和翻译配置再次使用时，直接显示已有译文。",
                         self.cache_enabled, lambda: save_toggle("cache_enabled", self.cache_enabled))
        actions = tk.Frame(card, bg=app.colors["surface"])
        actions.pack(fill="x", pady=(px(10), 0))
        app.ui.button(actions, "历史与收藏", app.history_button.invoke,
                      primary=False, compact=True).pack(side="left")

        def clear_cache():
            if app.history is None:
                app._status(app.history_error, app.colors["error"])
                return
            try:
                app.history.clear_cache()
            except OSError:
                app._status("无法清空翻译缓存。", app.colors["error"])
            else:
                app._status("翻译缓存已清空。", app.colors["success"])

        app.ui.button(actions, "清空缓存", clear_cache, primary=False, compact=True).pack(
            side="left", padx=(px(8), 0),
        )
        card = settings_card(parent, app)
        card.pack(fill="x")
        card.columnconfigure(0, weight=1)
        settings_label(card, app, "空闲释放本地模型", bold=True, card=True).grid(row=0, column=0, sticky="w")
        settings_label(card, app, "下次翻译时自动加载。", size=9, muted=True, card=True).grid(
            row=1, column=0, sticky="w", pady=(px(4), 0),
        )
        idle_choices = {"始终保留": 0, **{f"{minutes} 分钟": minutes for minutes in (5, 10, 15, 30, 60)}}
        self.idle_minutes = tk.StringVar(self, next(label for label, value in idle_choices.items()
                                                   if value == app.preferences.idle_minutes))
        idle = ttk.Combobox(
            card, textvariable=self.idle_minutes, values=tuple(idle_choices), state="readonly",
            style="Win.TCombobox", width=15, font=(app.ui.font, 10),
        )
        idle.grid(row=0, column=1, rowspan=2, padx=(px(12), 0), sticky="e")

        def save_idle(_event):
            if not app.update_preferences(idle_minutes=idle_choices[self.idle_minutes.get()]):
                self.idle_minutes.set(next(label for label, value in idle_choices.items()
                                           if value == app.preferences.idle_minutes))

        idle.bind("<<ComboboxSelected>>", save_idle)
        self._line(card).grid(row=2, columnspan=2, sticky="ew", pady=px(12))
        settings_label(card, app, "截屏识别布局", bold=True, card=True).grid(row=3, column=0, sticky="w")
        layouts = {"自动分析": "auto", "单块文字": "block", "零散文字": "sparse"}
        self.ocr_layout = tk.StringVar(self, next(label for label, value in layouts.items()
                                                 if value == app.preferences.ocr_layout))
        layout = ttk.Combobox(
            card, textvariable=self.ocr_layout, values=tuple(layouts), state="readonly",
            style="Win.TCombobox", width=15, font=(app.ui.font, 10),
        )
        layout.grid(row=3, column=1, sticky="e", padx=(px(12), 0))

        def save_layout(_event):
            if not app.update_preferences(ocr_layout=layouts[self.ocr_layout.get()]):
                self.ocr_layout.set(next(label for label, value in layouts.items()
                                         if value == app.preferences.ocr_layout))

        layout.bind("<<ComboboxSelected>>", save_layout)

    def refresh_shortcuts(self):
        settings = self.app.interaction
        self.shortcut_summary.configure(
            text=f"划词  {settings.selection.label}    ·    截屏  {settings.screenshot.label}",
        )

    def _switch_row(self, parent, title, description, variable, command):
        app, px = self.app, self.app._px
        row = tk.Frame(parent, bg=app.colors["surface"])
        row.pack(fill="x")
        row.columnconfigure(0, weight=1)
        settings_label(row, app, title, bold=True, card=True).grid(row=0, column=0, sticky="w")
        settings_label(row, app, description, size=9, muted=True, card=True).grid(
            row=1, column=0, sticky="w", pady=(px(4), 0),
        )
        toggle = ttk.Checkbutton(row, variable=variable, command=command, style="Win.TCheckbutton")
        toggle.grid(row=0, column=1, rowspan=2, padx=(px(8), 0), sticky="e")

        def refresh_label(*_args):
            toggle.configure(text="开  " if variable.get() else "关  ")

        trace = variable.trace_add("write", refresh_label)
        toggle.bind("<Destroy>", lambda _event: variable.trace_remove("write", trace))
        refresh_label()
        return toggle

"""Display preferences and a live sample of the translation layout."""

import tkinter as tk
from tkinter import ttk

from display_settings import (
    BUTTON_LABELS, DEFAULT_FONT_LABEL, MAX_FONT_SIZE, MAX_SPACING, MIN_FONT_SIZE,
    MIN_SPACING, DisplaySettings,
)
from popup_layout import popup_text_height
from rich_text import RichText
from settings_widgets import settings_card, settings_label


_FIRST_PARAGRAPH = "好的想法始于一个问题。"
_SECOND_PARAGRAPH_START = "每天留一点时间核对译文，"
_PREVIEW_TEXT = f"{_FIRST_PARAGRAPH}\n{_SECOND_PARAGRAPH_START}细节会更清楚。"
_PREVIEW_COLUMN_MIN_WIDTH = 262


class DisplaySettingsPanel(tk.Frame):
    def __init__(self, parent, app, render_text):
        super().__init__(parent, bg=app.colors["base"])
        self.app = app
        self.render_text = render_text
        self.display_family = tk.StringVar(self)
        self.display_font_size = tk.StringVar(self)
        self.display_spacing = tk.StringVar(self)
        self.display_button_size = tk.StringVar(self)
        self._stacked = None
        self._measure_job = None
        self._sync_controls()
        self._build_controls()
        self._build_preview()
        self.columnconfigure(0, weight=5)
        self._place_preview(stacked=False)
        self.bind("<Configure>", self._reflow)
        self._refresh_preview()

    def _build_controls(self):
        app, px = self.app, self.app._px
        settings_label(self, app, "译文外观", size=11, bold=True).grid(
            row=0, column=0, sticky="w", pady=(0, px(8)),
        )
        self.typography_card = settings_card(self, app, padding=(16, 2))
        self.typography_card.grid(row=1, column=0, sticky="ew")
        self.typography_card.columnconfigure(0, weight=1)
        self.font_picker = self._picker(
            self.typography_card, 0, "译文字体", self.display_family, tuple(app.font_choices),
        )
        self._divider(self.typography_card).grid(row=1, columnspan=2, sticky="ew")
        self._picker(
            self.typography_card, 2, "译文字号", self.display_font_size,
            tuple(f"{size} pt" for size in range(MIN_FONT_SIZE, MAX_FONT_SIZE + 1)),
        )
        self._divider(self.typography_card).grid(row=3, columnspan=2, sticky="ew")
        self._picker(
            self.typography_card, 4, "译文间距", self.display_spacing,
            tuple(f"{space} px" for space in range(MIN_SPACING, MAX_SPACING + 1)),
            detail="同时调整行距和段落间距",
        )

        options = tk.Frame(self, bg=app.colors["base"])
        options.grid(row=2, column=0, sticky="ew", pady=(px(20), 0))
        settings_label(options, app, "划词按钮", size=11, bold=True).pack(anchor="w", pady=(0, px(8)))
        card = settings_card(options, app, padding=(16, 2))
        card.pack(fill="x")
        card.columnconfigure(0, weight=1)
        self._picker(card, 0, "按钮大小", self.display_button_size, tuple(BUTTON_LABELS.values()))

    def _picker(self, parent, row, title, variable, choices, *, detail=None):
        app, px = self.app, self.app._px
        label = tk.Frame(parent, bg=app.colors["surface"])
        label.grid(row=row, column=0, padx=(0, px(12)), pady=px(10), sticky="w")
        settings_label(label, app, title, card=True).pack(anchor="w")
        if detail:
            settings_label(label, app, detail, size=9, muted=True, card=True).pack(anchor="w")
        control = ttk.Combobox(
            parent, textvariable=variable, values=choices, width=15, state="readonly",
            style="Win.TCombobox", font=(app.ui.font, 10), height=10,
        )
        control.grid(row=row, column=1, pady=px(10), sticky="ew")
        control.bind("<<ComboboxSelected>>", self.change_display)
        return control

    def _divider(self, parent):
        return tk.Frame(parent, bg=self.app.colors["border"], height=max(1, self.app._px(1)))

    def _build_preview(self):
        app, px, colors = self.app, self.app._px, self.app.colors
        self.preview = settings_card(self, app)
        settings_label(self.preview, app, "实时预览", size=11, bold=True, card=True).pack(anchor="w")

        sample = tk.Frame(
            self.preview, bg=colors["base"], padx=px(10), pady=px(9),
            highlightthickness=max(1, px(1)), highlightbackground=colors["border"],
        )
        sample.pack(fill="x", pady=(px(12), px(14)))
        header = tk.Frame(sample, bg=colors["base"])
        header.pack(fill="x")
        app.ui.label(header, "译文 · 简体中文", bg=colors["base"], color=colors["muted"], size=9).pack(side="left")
        copy = app.ui.button(
            header, "复制预览译文", lambda: app._copy_result(RichText(_PREVIEW_TEXT), app.root), primary=False,
            compact=True, icon="copy", icon_only=True, flat=True, bg=colors["base"],
        )
        copy.pack(side="right")
        app.tooltip.attach(copy, "复制预览译文")
        self._divider(sample).pack(fill="x", pady=(0, px(7)))
        self.preview_sample = tk.Frame(sample, bg=colors["base"], height=px(78))
        self.preview_sample.pack(fill="x")
        self.paragraph_preview = tk.Text(
            self.preview_sample, font=app.result_font, bg=colors["base"], fg=colors["ink"],
            height=1, width=1, wrap="char", relief="flat", highlightthickness=0,
            padx=0, pady=0, takefocus=False,
        )
        self.paragraph_preview.place(x=0, y=0, relwidth=1, relheight=1)
        self.preview_sample.bind("<Configure>", self._layout_sample)
        self.paragraph_preview.bind("<Configure>", self._queue_sample_measure)

        self._divider(self.preview).pack(fill="x")
        footer = tk.Frame(self.preview, bg=colors["surface"], height=px(52))
        footer.pack(fill="x", pady=(px(8), 0))
        footer.pack_propagate(False)
        settings_label(footer, app, "划词按钮预览", size=9, muted=True, card=True).pack(side="left")
        self.button_preview = app.translate_icons.preview(footer, app.display.button_size)
        self.button_preview.pack(side="right")

    def _layout_sample(self, _event=None):
        available = self.preview_sample.winfo_width()
        if available <= 1:
            return
        measure = self.app.result_font.measure
        # Give the second paragraph one automatic line wrap at normal sizes.
        preferred = max(measure(_FIRST_PARAGRAPH), measure(_SECOND_PARAGRAPH_START)) + self.app._px(2)
        self.paragraph_preview.place_configure(relwidth=0, width=min(available, preferred))
        self._queue_sample_measure()

    def _queue_sample_measure(self, _event=None):
        if self._measure_job is None:
            self._measure_job = self.after_idle(self._measure_sample)

    def _measure_sample(self):
        self._measure_job = None
        if not self.paragraph_preview.winfo_ismapped() or self.paragraph_preview.winfo_width() <= 1:
            return
        px = self.app._px
        height, _ = popup_text_height(self.paragraph_preview, self.winfo_screenheight())
        height = max(px(78), height + px(3))
        if height != int(self.preview_sample.cget("height")):
            self.preview_sample.configure(height=height)

    def _reflow(self, event):
        minimum = self.typography_card.winfo_reqwidth() + self.app._px(_PREVIEW_COLUMN_MIN_WIDTH)
        stacked = event.width < minimum
        if stacked != self._stacked:
            self._place_preview(stacked=stacked)

    def _place_preview(self, *, stacked):
        px = self.app._px
        self._stacked = stacked
        self.columnconfigure(1, weight=0 if stacked else 3, minsize=0 if stacked else px(_PREVIEW_COLUMN_MIN_WIDTH))
        if stacked:
            self.preview.grid(row=3, column=0, rowspan=1, sticky="ew", padx=0, pady=(px(20), 0))
        else:
            self.preview.grid(row=1, column=1, rowspan=2, sticky="nsew", padx=(px(16), 0), pady=0)

    def _sync_controls(self):
        settings = self.app.display
        family = next(
            (label for label, name in self.app.font_choices.items() if name == settings.font_family),
            DEFAULT_FONT_LABEL,
        )
        self.display_family.set(family)
        self.display_font_size.set(f"{settings.font_size} pt")
        self.display_spacing.set(f"{settings.spacing} px")
        self.display_button_size.set(BUTTON_LABELS[settings.button_size])

    def _refresh_preview(self):
        app = self.app
        self.render_text(self.paragraph_preview, _PREVIEW_TEXT, app._px(app.display.spacing), translation=True)
        app.translate_icons.resize(self.button_preview, app.display.button_size)
        self._layout_sample()

    def change_display(self, _event=None):
        app = self.app
        updated = DisplaySettings(
            font_family=app.font_choices[self.display_family.get()],
            font_size=int(self.display_font_size.get().split()[0]),
            button_size=next(size for size, label in BUTTON_LABELS.items() if label == self.display_button_size.get()),
            spacing=int(self.display_spacing.get().split()[0]),
        )
        if updated != app.display:
            if app._apply_display_settings(updated):
                self._refresh_preview()
            else:
                self._sync_controls()

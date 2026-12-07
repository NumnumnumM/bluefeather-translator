"""Windows colors, typography, and control styles for the Tk interface."""

import ctypes
import tkinter as tk
import winreg
from ctypes import wintypes
from math import isqrt
from tkinter import font, ttk
from weakref import WeakKeyDictionary

from display_settings import BUTTON_SIZES
from vector_icons import VectorIcons


LIGHT = {
    "base": "#F3F3F3", "surface": "#FFFFFF", "layer": "#F9F9F9",
    "chrome": "#EDF1F8", "accent_text": "#1855BE",
    "ink": "#1B1B1B", "muted": "#5D5D5D", "border": "#E0E0E0",
    "accent": "#005FB8", "accent_hover": "#0759A2", "accent_press": "#184F83",
    "accent_ink": "#FFFFFF", "hover": "#EFEFEF", "pressed": "#E7E7E7",
    "disabled": "#E9E9E9", "disabled_ink": "#777777",
    "selection": "#CEE8FF", "selection_ink": "#172A3A",
    "settings_selected": "#D9E7FC", "settings_selected_ink": "#154696",
    "success": "#0F783B", "error": "#A4262C",
}
DARK = {
    "base": "#191C22", "surface": "#222730", "layer": "#262C36",
    "chrome": "#20252D", "accent_text": "#9CC2FF",
    "ink": "#E8EDF6", "muted": "#AEB8C8", "border": "#353D49",
    "accent": "#235CD8", "accent_hover": "#2B66E3", "accent_press": "#1A4DBD",
    "accent_ink": "#FFFFFF", "hover": "#303A4A", "pressed": "#394456",
    "disabled": "#292F39", "disabled_ink": "#8993A3",
    "selection": "#2F4C76", "selection_ink": "#F2F6FD",
    "settings_selected": "#243C64", "settings_selected_ink": "#C9DEFF",
    "success": "#66CE79", "error": "#FFA3A8",
}

# Explicit colors used by classic Tk widgets. ttk styles have their own palettes.
_WIDGET_COLORS = (
    "base", "surface", "layer", "chrome", "ink", "muted", "border", "accent",
    "selection", "selection_ink", "success", "error",
)
_COLOR_OPTIONS = (
    "background", "foreground", "highlightbackground", "highlightcolor",
    "insertbackground", "selectbackground", "selectforeground", "readonlybackground",
)
_DROPDOWN_COLORS = {
    "background": "surface", "foreground": "ink",
    "selectBackground": "selection", "selectForeground": "selection_ink",
}


def _dark_mode():
    path = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, path) as key:
            value, _ = winreg.QueryValueEx(key, "AppsUseLightTheme")
            return value == 0
    except OSError:
        return False


def _colorref(color):
    return int.from_bytes(bytes.fromhex(color[1:]), "little")


def _client_animations():
    enabled = wintypes.BOOL(True)
    ctypes.windll.user32.SystemParametersInfoW(0x1042, 0, ctypes.byref(enabled), 0)  # SPI_GETCLIENTAREAANIMATION
    return bool(enabled.value)


def decorate_window(handle, dark, palette=None, *, compact=False):
    set_attribute = ctypes.windll.dwmapi.DwmSetWindowAttribute
    set_attribute.argtypes = (
        wintypes.HWND, wintypes.DWORD, ctypes.c_void_p, wintypes.DWORD,
    )
    set_attribute.restype = ctypes.c_long
    attributes = {20: int(dark), 33: 3 if compact else 2}
    if palette is not None and not compact:
        attributes[35] = _colorref(palette["chrome"])
        attributes[36] = _colorref(palette["ink"])
    for attribute, value in attributes.items():
        data = wintypes.DWORD(value)
        set_attribute(handle, attribute, ctypes.byref(data), ctypes.sizeof(data))


class Appearance:
    def __init__(self, root, px):
        self.root = root
        self.px = px
        self.dark = _dark_mode()
        self.motion = _client_animations()
        self.colors = dict(DARK if self.dark else LIGHT)
        families = set(font.families(root))
        self.latin_font = next(
            (name for name in ("Segoe UI Variable Text", "Segoe UI Variable", "Segoe UI")
             if name in families),
            "Microsoft YaHei UI",
        )
        self.font = "Microsoft YaHei UI" if "Microsoft YaHei UI" in families else self.latin_font
        self.images = []
        self.icons = VectorIcons(root)
        self._button_icons = WeakKeyDictionary()
        self._decorated_windows = WeakKeyDictionary()
        self._flat_buttons = {}
        self._popup_dpis = set()
        self.style = ttk.Style(root)
        self._use_theme()

    def _use_theme(self):
        name = "BlueFeatherDark" if self.dark else "BlueFeatherLight"
        new_theme = name not in self.style.theme_names()
        if new_theme:
            self.style.theme_create(name, parent="clam")
        self.style.theme_use(name)
        self._dropdown_options()
        if not new_theme:
            return
        self.style.configure(".", background=self.colors["base"], foreground=self.colors["ink"])
        self._buttons()
        self._cards()
        self._inputs()
        self._model_button()
        self._glossary()
        self._settings_navigation()
        self.style.layout("Win.Selection.TButton", [
            ("Button.label", {"sticky": "nsew"}),
        ])
        self.style.layout("Win.SelectionPreview.TLabel", [
            ("Label.label", {"sticky": "nsew"}),
        ])
        for style in ("Win.Selection.TButton", "Win.SelectionPreview.TLabel"):
            self.style.configure(style, anchor="center", padding=0, background=self.colors["surface"])
        self.style.map("Win.Selection.TButton", background=[
            ("pressed", self.colors["pressed"]), ("active", self.colors["hover"]),
        ])

    def sync_system_theme(self):
        dark = _dark_mode()
        if dark == self.dark:
            return None
        previous = self.colors.copy()
        self.dark = dark
        self.colors.update(DARK if dark else LIGHT)
        self._use_theme()
        for dpi in self._popup_dpis.copy():
            self.popup_theme(dpi)
        for style, (role, compact) in self._flat_buttons.items():
            self._flat_button(style, self.colors[role], compact)
        for button, (name, only, dpi) in list(self._button_icons.items()):
            if button.winfo_exists():
                self.set_button_icon(button, name, only=only, dpi=dpi)
        color_map = {previous[key].lower(): self.colors[key] for key in _WIDGET_COLORS}
        self._recolor_widgets(self.root, color_map)
        for window, compact in list(self._decorated_windows.items()):
            if window.winfo_exists() and window.winfo_ismapped():
                self.decorate(window, compact=compact)
        return previous

    def decorate(self, window, *, compact=False):
        self._decorated_windows[window] = compact
        decorate_window(int(window.frame(), 0), self.dark, self.colors, compact=compact)

    def _recolor_widgets(self, widget, color_map):
        if isinstance(widget, ttk.Combobox):
            self._recolor_dropdown(widget)
        elif not isinstance(widget, ttk.Widget):
            keys = widget.keys()
            changes = {}
            for option in _COLOR_OPTIONS:
                if option in keys:
                    value = color_map.get(str(widget.cget(option)).lower())
                    if value is not None:
                        changes[option] = value
            if changes:
                widget.configure(**changes)
        for child in widget.winfo_children():
            self._recolor_widgets(child, color_map)

    def _dropdown_options(self):
        for resource, role in _DROPDOWN_COLORS.items():
            self.root.option_add(f"*TCombobox*Listbox.{resource}", self.colors[role])
        self.root.option_add("*TCombobox*Listbox.font", (self.font, 10))

    def _recolor_dropdown(self, widget):
        # Tk creates the listbox in Tcl on first open, outside the Python widget tree.
        listbox = f"{widget}.popdown.f.l"
        if self.root.tk.getboolean(self.root.tk.call("winfo", "exists", listbox)):
            options = tuple(item for name, role in _DROPDOWN_COLORS.items()
                            for item in (f"-{name.lower()}", self.colors[role]))
            self.root.tk.call(listbox, "configure", *options)

    def label(self, parent, text, *, size=10, bold=False, color=None, bg=None, latin=False):
        colors = self.colors
        return tk.Label(
            parent, text=text, font=(self.latin_font if latin else self.font, size, "bold" if bold else "normal"),
            bg=bg or colors["base"], fg=color or colors["ink"], padx=0, pady=0,
        )

    def button(self, parent, text, command, *, primary=True, compact=False, icon=None,
               icon_only=False, flat=False, bg=None):
        style = "Win.Accent.TButton" if primary else "Win.Quiet.TButton"
        if compact:
            style = "Compact." + style
        if flat:
            role = next(key for key in ("base", "chrome", "surface") if self.colors[key] == (bg or self.colors["base"]))
            style = f"{'Compact.' if compact else ''}Win.Flat{role.title()}.TButton"
            self._flat_buttons[style] = (role, compact)
            self._flat_button(style, self.colors[role], compact)
        button = ttk.Button(parent, text=text, command=command, style=style, cursor="hand2", width=0)
        if icon:
            self.set_button_icon(button, icon, only=icon_only)
        return button

    def set_button_icon(self, button, name, *, only=False, dpi=None):
        self._button_icons[button] = (name, only, dpi)
        size = max(1, self.px(16) if dpi is None else round(16 * dpi / 96))
        canvas = (size, size) if only else (size + max(2, size // 3), size)
        normal = self.icons.image(name, size, self.colors["ink"], canvas_size=canvas)
        disabled = self.icons.image(name, size, self.colors["disabled_ink"], canvas_size=canvas)
        button.configure(image=(normal, "disabled", disabled), compound="image" if only else "left")

    def _flat_button(self, style, background, compact):
        if self.style.configure(style) is not None:
            return
        self.style.configure(style, background=background, bordercolor=background,
                             lightcolor=background, darkcolor=background, borderwidth=0, relief="flat",
                             font=(self.font, 10), padding=(self.px(7 if compact else 10), self.px(4)))
        c = self.colors
        self.style.map(style, background=[("disabled", background), ("pressed", c["pressed"]),
                                          ("active", c["hover"])],
                       foreground=[("disabled", c["disabled_ink"])])

    def _model_button(self):
        px, style, c = self.px, self.style, self.colors
        arrow = self.icons.image("chevron", px(16), c["muted"], canvas_size=(px(22), px(16)))
        style.element_create("Win.Model.chevron", "image", arrow)
        style.layout("Model.Win.Quiet.TButton", [
            ("Win.Quiet.background", {"sticky": "nsew", "children": [
                ("Button.padding", {"sticky": "nsew", "children": [
                    ("Win.Model.chevron", {"side": "right", "sticky": ""}),
                    ("Button.label", {"sticky": "nsew"}),
                ]}),
            ]}),
        ])
        style.configure("Model.Win.Quiet.TButton", padding=(px(9), px(4)))

    def _rounded_image(self, fill, border, radius, size, *, transparent=False, stroke=1, background=None):
        image = tk.PhotoImage(master=self.root, width=size, height=size)
        if not transparent:
            image.put(background or self.colors["base"], to=(0, 0, size, size))
        self.images.append(image)
        # The corners stay fixed when ttk stretches the center of the image.
        for y in range(size):
            dy = max(0, radius - y - 1, y - (size - radius))
            edge = radius - isqrt(radius * radius - dy * dy)
            image.put(border, to=(edge, y, size - edge, y + 1))
            if stroke <= y < size - stroke and size - edge * 2 > stroke * 2:
                image.put(fill, to=(edge + stroke, y, size - edge - stroke, y + 1))
        return image

    def _buttons(self, namespace="Win", *, px=None, font_size=10):
        c = self.colors
        px = px or self.px
        r = max(3, px(5))
        # ttk tiles the center. A larger tile avoids a draw call for each pixel.
        size = r * 2 + px(40)
        for name, states, fg in (
            ("Accent", (c["accent"], c["accent_hover"], c["accent_press"]), c["accent_ink"]),
            ("Quiet", (c["surface"], c["hover"], c["pressed"]), c["ink"]),
        ):
            element = f"{namespace}.{name}.background"
            normal, hover, pressed = (
                self._rounded_image(fill, fill if name == "Accent" else c["border"], r, size, transparent=True)
                for fill in states
            )
            focus = self._rounded_image(states[0], c["ink"], r, size, transparent=True)
            disabled = self._rounded_image(c["disabled"], c["border"], r, size, transparent=True)
            self.style.element_create(
                element, "image", normal, ("disabled", disabled), ("pressed", pressed),
                ("focus", focus), ("active", hover), border=r + 1, sticky="nsew",
                width=0, height=0,
            )
            style = f"{namespace}.{name}.TButton"
            self.style.layout(style, [
                (element, {"sticky": "nsew", "children": [
                    ("Button.padding", {"sticky": "nsew", "children": [
                        ("Button.label", {"sticky": "nsew"}),
                    ]}),
                ]}),
            ])
            self.style.configure(
                style, font=(self.font, font_size), foreground=fg, anchor="center",
                padding=(px(15), px(3)),
            )
            self.style.configure("Compact." + style, padding=(px(6), px(1)))
            self.style.map(style, foreground=[("disabled", c["disabled_ink"])])

    def popup_theme(self, dpi):
        self._popup_dpis.add(dpi)
        namespace = f"Popup{dpi}"
        if self.style.configure(f"{namespace}.Accent.TButton") is None:
            def px(value):
                return round(value * dpi / 96)

            self._buttons(namespace, px=px, font_size=-max(1, round(9 * dpi / 72)))
            self.style.configure(f"{namespace}.Vertical.TScrollbar", arrowsize=px(9))
        return namespace

    def _cards(self):
        c = self.colors
        radius = max(3, self.px(8))
        image = self._rounded_image(c["surface"], c["border"], radius, radius * 2 + self.px(64))
        self.style.element_create(
            "Win.Card.background", "image", image, border=radius + 1, sticky="nsew", width=0, height=0,
        )
        self.style.layout("Win.Card.TFrame", [
            ("Win.Card.background", {"sticky": "nsew", "children": [
                ("Frame.padding", {"sticky": "nsew"}),
            ]}),
        ])

    def _settings_navigation(self):
        c, px = self.colors, self.px
        r = max(3, px(7))
        size = r * 2 + px(34)

        def surface(fill, outline):
            return self._rounded_image(c[fill], c[outline], r, size, background=c["chrome"])

        normal = surface("chrome", "chrome")
        hover = surface("hover", "hover")
        selected = surface("settings_selected", "settings_selected")
        focus = surface("chrome", "accent_text")
        selected_focus = surface("settings_selected", "accent_text")
        self.style.element_create(
            "Settings.Navigation.background", "image", normal, ("selected", "focus", selected_focus),
            ("selected", selected), ("focus", focus), ("active", hover),
            border=r + 1, sticky="nsew", width=0, height=0,
        )
        for style, label in (("Settings.Nav.TRadiobutton", "Radiobutton.label"),
                             ("Settings.Nav.TButton", "Button.label")):
            self.style.layout(style, [
                ("Settings.Navigation.background", {"sticky": "nsew", "children": [
                    ("Button.padding", {"sticky": "nsew", "children": [(label, {"sticky": "nsew"})]}),
                ]}),
            ])
            self.style.configure(style, anchor="w", padding=(px(10), px(7)),
                                 font=(self.font, 10), foreground=c["ink"], background=c["chrome"])
            self.style.map(style, foreground=[("selected", c["settings_selected_ink"])])

    def _combobox_chevron(self, color):
        return self.icons.image(
            "chevron", self.px(16), color, canvas_size=(self.px(22), self.px(16)),
        )

    def _combobox(self):
        c = self.colors
        style = self.style
        radius = max(3, self.px(5))
        stroke = max(1, self.px(1))
        size = radius * 2 + self.px(40)
        normal, hover, focus, pressed, disabled = (
            self._rounded_image(fill, outline, radius, size, transparent=True, stroke=stroke)
            for fill, outline in (
                (c["layer"], c["border"]),
                (c["hover"], c["border"]),
                (c["layer"], c["accent"]),
                (c["pressed"], c["accent"]),
                (c["disabled"], c["border"]),
            )
        )
        style.element_create(
            "Win.Combo.field", "image", normal, ("disabled", disabled), ("pressed", pressed),
            ("focus", focus), ("hover", hover), ("active", hover), border=radius + stroke,
            padding=(self.px(9), self.px(5), self.px(5), self.px(5)),
            width=0, height=0, sticky="nsew",
        )
        arrow = self._combobox_chevron(c["muted"])
        arrow_active = self._combobox_chevron(c["ink"])
        style.element_create(
            "Win.Combo.downarrow", "image", arrow,
            ("disabled", self._combobox_chevron(c["disabled_ink"])),
            ("pressed", arrow_active), ("focus", arrow_active),
            ("hover", arrow_active), ("active", arrow_active),
        )
        style.layout("Win.TCombobox", [
            ("Win.Combo.field", {"sticky": "nsew", "children": [
                ("Win.Combo.downarrow", {"side": "right", "sticky": ""}),
                ("Combobox.textarea", {"sticky": "nsew"}),
            ]}),
        ])
        style.configure(
            "Win.TCombobox", foreground=c["ink"], selectforeground=c["ink"],
            selectbackground=c["layer"],
        )
        style.map(
            "Win.TCombobox", foreground=[("disabled", c["disabled_ink"])],
            selectbackground=[
                ("disabled", c["disabled"]), ("pressed", c["pressed"]), ("focus", c["layer"]),
                ("hover", c["hover"]), ("active", c["hover"]),
            ],
        )
        style.configure(
            "ComboboxPopdownFrame", background=c["surface"], bordercolor=c["border"],
        )

    def _inputs(self):
        c = self.colors
        style = self.style
        self._combobox()
        style.configure(
            "Vertical.TScrollbar", background=c["border"], troughcolor=c["surface"],
            bordercolor=c["surface"], lightcolor=c["surface"], darkcolor=c["surface"],
            arrowcolor=c["muted"], arrowsize=self.px(10), gripcount=0,
        )
        style.layout("Vertical.TScrollbar", [
            ("Vertical.Scrollbar.trough", {"sticky": "ns", "children": [
                ("Vertical.Scrollbar.thumb", {"sticky": "nswe"}),
            ]}),
        ])
        self._switches()

    def _glossary(self):
        c, style, px = self.colors, self.style, self.px
        style.configure(
            "Glossary.Treeview", background=c["surface"], fieldbackground=c["surface"],
            foreground=c["ink"], bordercolor=c["border"], rowheight=px(25),
            font=(self.font, 10),
        )
        style.configure(
            "Glossary.Treeview.Heading", background=c["layer"], foreground=c["ink"],
            bordercolor=c["border"], font=(self.font, 9, "bold"),
        )
        style.map("Glossary.Treeview.Heading", background=[("active", c["layer"])])
        style.map("Glossary.Treeview", background=[("selected", c["selection"])],
                  foreground=[("selected", c["selection_ink"])])

    def _switch_image(self, selected, disabled=False):
        px, c = self.px, self.colors
        width, height = px(39), px(20)
        image = tk.PhotoImage(master=self.root, width=width, height=height)
        self.images.append(image)
        image.put(c["surface"], to=(0, 0, width, height))

        def pill(x, y, w, h, color):
            radius = h // 2
            for row in range(h):
                dy = max(0, radius - row - 1, row - (h - radius))
                edge = radius - isqrt(radius * radius - dy * dy)
                image.put(color, to=(x + edge, y + row, x + w - edge, y + row + 1))

        outline = c["disabled_ink"] if disabled else c["accent" if selected else "muted"]
        pill(0, 0, width, height, outline)
        if not selected:
            border = max(1, px(1))
            pill(border, border, width - 2 * border, height - 2 * border, c["surface"])
        dot, inset = px(12), px(4)
        pill(width - dot - inset if selected else inset, inset, dot, dot,
             c["accent_ink"] if selected else outline)
        return image

    def _switches(self):
        c, style = self.colors, self.style
        style.element_create(
            "Win.Switch.indicator", "image", self._switch_image(False),
            ("disabled", "selected", self._switch_image(True, True)),
            ("disabled", self._switch_image(False, True)),
            ("selected", self._switch_image(True)),
        )
        style.layout("Win.TCheckbutton", [
            ("Checkbutton.padding", {"sticky": "nsew", "children": [
                ("Checkbutton.focus", {"side": "left", "sticky": "w", "children": [
                    ("Checkbutton.label", {"sticky": "nsew"}),
                ]}),
                ("Win.Switch.indicator", {"side": "right", "sticky": ""}),
            ]}),
        ])
        style.configure(
            "Win.TCheckbutton", background=c["surface"], foreground=c["ink"],
            font=(self.font, 10), padding=(self.px(4), 0),
        )
        style.map(
            "Win.TCheckbutton", background=[("active", c["surface"])],
            foreground=[("disabled", c["disabled_ink"])],
        )


class TranslationIcons:
    """Render the app icon for the selection button and its settings preview."""

    def __init__(self, ui):
        self.ui = ui

    def _image(self, size, dpi):
        px = self.ui.px if dpi is None else lambda value: round(value * dpi / 96)
        return self.ui.icons.image("brand", px(BUTTON_SIZES[size]))

    def button(self, parent, command, size):
        button = ttk.Button(
            parent, text="翻译", command=command, width=0, cursor="hand2",
            style="Win.Selection.TButton",
        )
        self.resize(button, size)
        return button

    def preview(self, parent, size):
        preview = ttk.Label(parent, style="Win.SelectionPreview.TLabel")
        self.resize(preview, size)
        return preview

    def resize(self, widget, size, *, dpi=None):
        widget.configure(image=self._image(size, dpi), compound="image")

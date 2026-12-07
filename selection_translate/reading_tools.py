"""Original-text correction, aligned reading, and local Windows speech."""

import os
import re
import subprocess
import threading
import tkinter as tk
from pathlib import Path
from tkinter import font, ttk

from rich_text import as_rich_text


_ITEM = re.compile(r"^\s*(?:[-*•#>]|\d+[.)、])")
_CJK = re.compile(r"[\u3400-\u9fff]")
WORD_PROMPT = (
    "请用{target_language}解释下面这个词。分项给出词性、常见释义、两个简短例句及对应翻译。"
    "如有多种常见含义请区分。无法确定的内容请注明。仅输出词卡正文。\n\n{text}"
)


def is_word(text):
    value = text.strip()
    return (len(value) <= 64 and bool(re.fullmatch(r"[A-Za-zÀ-ž]+(?:['’-][A-Za-zÀ-ž]+)*", value))
            and all(character.isalpha() or character in "'’-" for character in value))


def merge_soft_lines(text):
    """Join OCR line wraps while retaining blank lines, list items and headings."""
    output = []
    for line in text.replace("\r\n", "\n").replace("\r", "\n").split("\n"):
        line = line.strip()
        if not output or not line or not output[-1] or _ITEM.match(line) or _ITEM.match(output[-1]):
            output.append(line)
            continue
        previous = output[-1]
        if previous.endswith((".", "!", "?", "。", "！", "？", ":", "：")):
            output.append(line)
        elif previous.endswith("-") and line[:1].islower() and previous[-2:-1].isalpha():
            output[-1] = previous[:-1] + line
        else:
            join = "" if _CJK.search(previous[-1:] + line[:1]) else " "
            output[-1] += join + line
    return "\n".join(output)


def _window(app, title, width=640, height=460, *, anchor=None):
    window = tk.Toplevel(app.root, bg=app.colors["base"])
    window.withdraw()
    window.title(title)
    if app.root.state() != "withdrawn":
        window.transient(app.root)
    center = anchor or (app.root.winfo_rootx() + app.root.winfo_width() // 2,
                        app.root.winfo_rooty() + app.root.winfo_height() // 2)
    from monitor_dpi import monitor_at
    monitor = monitor_at(center)
    work = monitor.work if monitor else None
    px = monitor.px if anchor and monitor else app._px
    w, h = px(width), px(height)
    if work:
        w, h = min(w, work.right - work.left - 20), min(h, work.bottom - work.top - 40)
    x, y = center[0] - w // 2, center[1] - h // 2
    if work:
        x = max(work.left, min(x, work.right - w))
        y = max(work.top, min(y, work.bottom - h))
    window.geometry(f"{w}x{h}+{x}+{y}")
    window.minsize(min(w, px(430)), min(h, px(280)))
    return window


def _editor(parent, app, *, readonly=False, px=None, text_font=None):
    c, px = app.colors, px or app._px
    frame = tk.Frame(parent, bg=c["surface"])
    text = tk.Text(
        frame, width=1, height=1, wrap="word", undo=not readonly,
        font=text_font or app.result_font, bg=c["surface"], fg=c["ink"], insertbackground=c["ink"],
        selectbackground=c["selection"], selectforeground=c["selection_ink"],
        relief="flat", padx=px(12), pady=px(10), highlightthickness=0,
    )
    scroll = ttk.Scrollbar(frame, command=text.yview)
    scroll.pack(side="right", fill="y")
    text.configure(yscrollcommand=scroll.set)
    text.pack(fill="both", expand=True)
    return frame, text


def show_source_editor(app, text, on_save, on_close, *, anchor=None):
    window = _window(app, "校正原文", anchor=anchor)
    px, c = app._px, app.colors
    monitor = None
    if anchor is not None:
        from monitor_dpi import monitor_at
        monitor = monitor_at(anchor)
        if monitor:
            px = monitor.px
    body = tk.Frame(window, bg=c["base"], padx=px(16), pady=px(14))
    body.pack(fill="both", expand=True)
    app.ui.label(body, "校正原文", size=17, bold=True).pack(anchor="w")
    app.ui.label(body, "修改识别文字后重新翻译，可先整理 PDF 中的折行。", size=9, color=c["muted"]).pack(
        anchor="w", pady=(px(4), px(10)),
    )
    text_font = (app._result_family(), monitor.font_pixels(app.display.font_size)) if monitor else None
    frame, editor = _editor(body, app, px=px, text_font=text_font)
    frame.pack(fill="both", expand=True)
    editor.insert("1.0", text)
    editor.edit_reset()
    footer = tk.Frame(body, bg=c["base"])
    footer.pack(fill="x", pady=(px(10), 0))
    feedback = app.ui.label(body, "", size=9, color=c["error"])
    feedback.pack(anchor="w")

    def close():
        window.destroy()
        on_close()

    def save():
        value = editor.get("1.0", "end-1c")
        if not value.strip():
            feedback.configure(text="请保留要翻译的原文。")
            return
        from translation_backend import MAX_DOCUMENT_CHARS
        if len(value) > MAX_DOCUMENT_CHARS:
            feedback.configure(text=f"一次最多翻译 {MAX_DOCUMENT_CHARS:,} 个字符。")
            return
        window.destroy()
        on_save(value)

    def merge():
        editor.edit_separator()
        value = merge_soft_lines(editor.get("1.0", "end-1c"))
        editor.delete("1.0", "end")
        editor.insert("1.0", value)
        editor.edit_separator()

    app.ui.button(footer, "合并折行", merge, primary=False, compact=True).pack(side="left")
    app.ui.button(footer, "重新翻译", save, compact=True).pack(side="right")
    app.ui.button(footer, "取消", close, primary=False, compact=True).pack(side="right", padx=px(7))
    window.protocol("WM_DELETE_WINDOW", close)
    window.bind("<Escape>", lambda _event: close())
    if monitor:
        namespace = app.ui.popup_theme(monitor.dpi)

        def scale_controls(parent):
            for widget in parent.winfo_children():
                if isinstance(widget, tk.Label):
                    configured = font.Font(root=window, font=widget.cget("font"))
                    size = abs(configured.cget("size"))
                    widget.configure(font=(configured.cget("family"), monitor.font_pixels(size),
                                           configured.cget("weight")))
                elif isinstance(widget, ttk.Button):
                    role = "Accent" if "Accent" in widget.cget("style") else "Quiet"
                    widget.configure(style=f"Compact.{namespace}.{role}.TButton")
                scale_controls(widget)

        scale_controls(body)
    window.deiconify()
    app.ui.decorate(window)
    window.grab_set()
    editor.focus_set()
    return window


def show_aligned_reading(app, segments, render_text):
    window = _window(app, "段落对照", 820, 550)
    px, c = app._px, app.colors
    body = tk.Frame(window, bg=c["base"], padx=px(16), pady=px(14))
    body.pack(fill="both", expand=True)
    heading = tk.Frame(body, bg=c["base"])
    heading.pack(fill="x")
    app.ui.label(heading, "段落对照", size=17, bold=True).pack(side="left")
    app.ui.label(heading, f"共 {len(segments)} 段", size=9, color=c["muted"]).pack(side="right")
    panes = tk.PanedWindow(body, orient="horizontal", bg=c["border"], sashwidth=px(5), bd=0)
    panes.pack(fill="both", expand=True, pady=(px(12), 0))
    listing = tk.Listbox(
        panes, width=21, font=(app.ui.font, 10), bg=c["surface"], fg=c["ink"],
        selectbackground=c["selection"], selectforeground=c["selection_ink"],
        exportselection=False, relief="flat", bd=0,
    )
    panes.add(listing, minsize=px(115))
    pair = tk.Frame(panes, bg=c["base"])
    panes.add(pair, minsize=px(230), stretch="always")
    app.ui.label(pair, "原文", size=10, color=c["muted"]).pack(anchor="w", pady=(0, px(5)))
    original_frame, original = _editor(pair, app, readonly=True)
    original_frame.pack(fill="both", expand=True)
    app.ui.label(pair, "译文", size=10, color=c["muted"]).pack(anchor="w", pady=(px(12), px(5)))
    translated_frame, translated = _editor(pair, app, readonly=True)
    translated_frame.pack(fill="both", expand=True)
    for index, (source, _) in enumerate(segments):
        preview = " ".join(as_rich_text(source).text.split())
        listing.insert("end", f"{index + 1}  {preview[:32]}")

    def select(_event=None):
        selection = listing.curselection()
        if selection:
            source, result = segments[selection[0]]
            render_text(original, source, px(4))
            render_text(translated, result, px(app.display.spacing), translation=True)

    listing.bind("<<ListboxSelect>>", select)
    listing.selection_set(0)
    select()
    window.bind("<Escape>", lambda _event: window.destroy())
    window.deiconify()
    app.ui.decorate(window)
    return window


class Speech:
    def __init__(self, report):
        self.report = report
        self._process = None
        self._lock = threading.Lock()
        self._closed = False
        self._serial = 0
        self._requested = False

    def speak(self, text):
        self.stop()
        if self._closed or not text.strip():
            return
        self._requested = True
        threading.Thread(target=self._run, args=(text, self._serial),
                         daemon=True, name="local-speech").start()

    def _run(self, text, serial):
        command = (
            "[Console]::InputEncoding = New-Object System.Text.UTF8Encoding($false); "
            "Add-Type -AssemblyName System.Speech; "
            "$speechReader = New-Object System.Speech.Synthesis.SpeechSynthesizer; "
            "try { $speechReader.Speak([Console]::In.ReadToEnd()) } finally { $speechReader.Dispose() }"
        )
        executable = Path(os.environ.get("SystemRoot", r"C:\Windows")) / "System32/WindowsPowerShell/v1.0/powershell.exe"
        try:
            with self._lock:
                if self._closed or serial != self._serial:
                    return
                process = subprocess.Popen(
                    [str(executable), "-NoProfile", "-NonInteractive", "-Command", command],
                    stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
                    creationflags=subprocess.CREATE_NO_WINDOW,
                )
                self._process = process
            process.communicate(text.encode("utf-8"))
            if process.returncode and self._process is process:
                self.report("Windows 朗读不可用，请检查系统语音功能。")
        except OSError:
            if serial == self._serial and not self._closed:
                self.report("无法启动 Windows 朗读。")
        finally:
            with self._lock:
                if self._process is locals().get("process"):
                    self._process = None
                if serial == self._serial:
                    self._requested = False

    def toggle(self, text):
        if self._requested:
            self.stop()
        else:
            self.speak(text)

    def stop(self):
        with self._lock:
            self._serial += 1
            self._requested = False
            process, self._process = self._process, None
            if process is not None and process.poll() is None:
                process.terminate()

    def close(self):
        self._closed = True
        self.stop()

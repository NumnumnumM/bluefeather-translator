"""Search, reuse, favourite, and export locally saved translations."""

import csv
from dataclasses import asdict
from datetime import datetime
import json
import os
from pathlib import Path
from tempfile import NamedTemporaryFile
import tkinter as tk
from tkinter import filedialog, messagebox, ttk

from history_store import MAX_HISTORY
from monitor_dpi import monitor_at
from translation_backend import TARGET_LANGUAGES


def _short_text(text):
    return " ".join(text.split())[:160]


def _local_time(value):
    try:
        return datetime.fromisoformat(value).astimezone().strftime("%m-%d %H:%M")
    except (ValueError, TypeError):
        return value


def _csv_text(value):
    # A saved selection should remain literal text when opened in a spreadsheet.
    return "'" + value if value.lstrip().startswith(("=", "+", "-", "@")) else value


def _write_export(path, records):
    path = Path(path)
    temporary = None
    try:
        encoding = "utf-8-sig" if path.suffix.casefold() == ".csv" else "utf-8"
        with NamedTemporaryFile("w", encoding=encoding, newline="", dir=path.parent, delete=False) as stream:
            temporary = Path(stream.name)
            if path.suffix.casefold() == ".csv":
                writer = csv.writer(stream)
                writer.writerow(("时间", "目标语言", "模型", "收藏", "原文", "译文"))
                for record in records:
                    writer.writerow((record.created_at, TARGET_LANGUAGES.get(record.target, record.target),
                                     _csv_text(record.model_label), "是" if record.favourite else "否",
                                     _csv_text(record.source.text), _csv_text(record.result.text)))
            else:
                json.dump([asdict(record) for record in records], stream, ensure_ascii=False,
                          indent=2, default=lambda value: sorted(value))
                stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def open_history_dialog(app, render_text=None):
    existing = getattr(app, "history_window", None)
    if existing is not None and existing.winfo_exists():
        existing.deiconify()
        existing.lift()
        existing.focus_set()
        return existing
    dialog = HistoryDialog(app, render_text)
    app.history_window = dialog.window
    return dialog.window


class HistoryDialog:
    def __init__(self, app, render_text=None):
        self.app = app
        self.render_text = render_text
        self.store = app.history
        self.records = {}
        self._search_job = None
        ui, c, px = app.ui, app.colors, app._px
        self.window = tk.Toplevel(app.root, bg=c["base"])
        self.window.withdraw()
        self.window.title("历史与收藏")
        self.window.transient(app.root)
        body = tk.Frame(self.window, bg=c["base"], padx=px(18), pady=px(14))
        body.pack(fill="both", expand=True)
        ui.label(body, "历史与收藏", size=18, bold=True).pack(anchor="w")
        ui.label(body, f"最多保留 {MAX_HISTORY} 条记录，收藏的内容优先保留。", size=9,
                 color=c["muted"]).pack(anchor="w", pady=(px(3), px(10)))

        search_row = tk.Frame(body, bg=c["base"])
        search_row.pack(fill="x")
        self.query = tk.StringVar(self.window)
        self.favourites = tk.BooleanVar(self.window, False)
        self.kind = tk.StringVar(self.window, "全部类型")
        ui.label(search_row, "搜索").pack(side="left", padx=(0, px(8)))
        self.search_field = tk.Entry(
            search_row, textvariable=self.query, font=(ui.font, 10), relief="flat", width=20,
            bg=c["surface"], fg=c["ink"], insertbackground=c["ink"], selectbackground=c["selection"],
            selectforeground=c["selection_ink"], highlightthickness=1, highlightbackground=c["border"],
            highlightcolor=c["accent"],
        )
        self.search_field.pack(side="left", fill="x", expand=True, ipady=px(4))
        kind_picker = ttk.Combobox(search_row, textvariable=self.kind, values=("全部类型", "生词卡"),
                                  style="Win.TCombobox", state="readonly", width=9, font=(ui.font, 10))
        kind_picker.pack(side="left", padx=(px(8), 0))
        kind_picker.bind("<<ComboboxSelected>>", lambda _event: self.refresh())
        ttk.Checkbutton(search_row, text="只看收藏", variable=self.favourites, command=self.refresh,
                        style="Win.TCheckbutton").pack(side="left", padx=(px(12), 0))
        self.query.trace_add("write", self._queue_search)

        middle = tk.Frame(body, bg=c["base"])
        middle.pack(fill="both", expand=True, pady=(px(10), 0))
        middle.columnconfigure(0, weight=1)
        middle.rowconfigure(0, weight=3)
        middle.rowconfigure(1, weight=2)
        listing = tk.Frame(middle, bg=c["base"])
        listing.grid(row=0, column=0, sticky="nsew")
        self.table = ttk.Treeview(
            listing, columns=("favourite", "time", "source", "target", "model"), show="headings",
            height=6, selectmode="browse", style="Glossary.Treeview",
        )
        for column, label, width in (("favourite", "收藏", 45), ("time", "时间", 105),
                                      ("source", "原文", 260), ("target", "目标语言", 80), ("model", "模型", 120)):
            self.table.heading(column, text=label, anchor="w")
            self.table.column(column, width=px(width), minwidth=px(36), stretch=column == "source", anchor="w")
        scroll = ttk.Scrollbar(listing, orient="vertical", command=self.table.yview)
        self.table.configure(yscrollcommand=scroll.set)
        scroll.pack(side="right", fill="y")
        self.table.pack(side="left", fill="both", expand=True)
        self.table.bind("<<TreeviewSelect>>", self._selected)
        self.table.bind("<Double-1>", lambda _event: self.reuse())

        previews = tk.Frame(middle, bg=c["base"])
        previews.grid(row=1, column=0, sticky="nsew", pady=(px(10), 0))
        previews.columnconfigure((0, 1), weight=1, uniform="history-preview")
        previews.rowconfigure(1, weight=1)
        self.previews = []
        for column, title in enumerate(("原文", "译文")):
            ui.label(previews, title, size=9, bold=True).grid(row=0, column=column, sticky="w", pady=(0, px(4)))
            frame = tk.Frame(previews, bg=c["surface"], highlightthickness=1, highlightbackground=c["border"])
            frame.grid(row=1, column=column, sticky="nsew", padx=(0, px(9)) if column == 0 else 0)
            text = tk.Text(
                frame, font=app.result_font, bg=c["surface"], fg=c["ink"], width=1, height=3, wrap="word",
                relief="flat", highlightthickness=0, state="disabled", padx=px(8), pady=px(6),
                selectbackground=c["selection"], selectforeground=c["selection_ink"],
            )
            scrollbar = ttk.Scrollbar(frame, orient="vertical", command=text.yview)
            text.configure(yscrollcommand=scrollbar.set)
            scrollbar.pack(side="right", fill="y")
            text.pack(side="left", fill="both", expand=True)
            self.previews.append(text)

        self.status = ui.label(body, "", size=9, color=c["muted"])
        self.status.configure(anchor="w", justify="left")
        self.status.pack(fill="x", pady=(px(8), px(5)))
        self.status.bind("<Configure>", lambda event: self.status.configure(wraplength=max(px(100), event.width)))
        actions = tk.Frame(body, bg=c["base"])
        actions.pack(fill="x")
        self.favourite_button = ui.button(actions, "收藏", self.toggle_favourite, primary=False, compact=True)
        self.favourite_button.pack(side="left")
        self.delete_button = ui.button(actions, "删除", self.delete, primary=False, compact=True)
        self.delete_button.pack(side="left", padx=px(6))
        ui.button(actions, "清空记录", self.clear, primary=False, compact=True).pack(side="left")
        self.reuse_button = ui.button(actions, "打开记录", self.reuse, compact=True)
        self.reuse_button.pack(side="right")
        ui.button(actions, "导出", self.export, primary=False, compact=True).pack(side="right", padx=px(6))
        self.window.bind("<Escape>", lambda _event: self.window.destroy())
        self.window.bind("<Destroy>", self._destroyed, add="+")
        self.refresh()
        self.window.update_idletasks()
        center = (app.root.winfo_rootx() + app.root.winfo_width() // 2,
                  app.root.winfo_rooty() + app.root.winfo_height() // 2)
        monitor = monitor_at(center)
        width, height = px(790), px(550)
        x, y = center[0] - width // 2, center[1] - height // 2
        if monitor:
            work = monitor.work
            width, height = min(width, work.right - work.left - px(20)), min(height, work.bottom - work.top - px(50))
            x = max(work.left, min(center[0] - width // 2, work.right - width))
            y = max(work.top, min(center[1] - height // 2, work.bottom - height))
        self.window.geometry(f"{width}x{height}+{x}+{y}")
        self.window.minsize(min(width, px(590)), min(height, px(400)))
        self.window.deiconify()
        self.window.wait_visibility()
        ui.decorate(self.window)
        self.window.grab_set()
        self.search_field.focus_set()

    def _queue_search(self, *_args):
        if self._search_job is not None:
            self.window.after_cancel(self._search_job)
        self._search_job = self.window.after(160, self.refresh)

    def _record(self):
        selected = self.table.selection()
        return self.records.get(selected[0]) if selected else None

    def _message(self, value, *, error=False):
        self.status.configure(text=value, fg=self.app.colors["error" if error else "muted"])

    def refresh(self):
        if self._search_job is not None:
            self.window.after_cancel(self._search_job)
        self._search_job = None
        previous = self.table.selection()
        try:
            records = self.store.search(self.query.get(), favourites=self.favourites.get(),
                                        kind="word" if self.kind.get() == "生词卡" else None)
        except OSError as error:
            self._message(str(error), error=True)
            return
        self.records = {str(record.id): record for record in records}
        self.table.delete(*self.table.get_children())
        for record in records:
            self.table.insert("", "end", iid=str(record.id), values=(
                "★" if record.favourite else "", _local_time(record.created_at), _short_text(record.source.text),
                TARGET_LANGUAGES.get(record.target, record.target), record.model_label,
            ))
        selection = previous[0] if previous and previous[0] in self.records else next(iter(self.records), None)
        if selection is not None:
            self.table.selection_set(selection)
            self.table.see(selection)
        self._selected()
        self._message(f"显示最近 {len(records)} 条匹配记录。" if records else "暂无匹配记录。")

    def _selected(self, _event=None):
        record = self._record()
        for button in (self.favourite_button, self.delete_button, self.reuse_button):
            button.state(["!disabled" if record else "disabled"])
        self.favourite_button.configure(text="取消收藏" if record and record.favourite else "收藏")
        contents = (record.source, record.result) if record else (None, None)
        for index, (widget, content) in enumerate(zip(self.previews, contents, strict=True)):
            if self.render_text is not None:
                self.render_text(widget, content or "", self.app._px(self.app.display.spacing), translation=index == 1)
            else:
                widget.configure(state="normal")
                widget.delete("1.0", "end")
                widget.insert("1.0", content.text if content else "")
                widget.configure(state="disabled")

    def toggle_favourite(self):
        record = self._record()
        if record is None:
            return
        try:
            self.store.set_favourite(record.id, not record.favourite)
        except OSError as error:
            self._message(str(error), error=True)
        else:
            self.refresh()

    def delete(self):
        record = self._record()
        if record is None:
            return
        try:
            self.store.delete(record.id)
        except OSError as error:
            self._message(str(error), error=True)
        else:
            self.refresh()

    def clear(self):
        if not messagebox.askyesno("清空记录", "清空全部历史记录和收藏？", parent=self.window):
            return
        try:
            self.store.clear()
        except OSError as error:
            self._message(str(error), error=True)
        else:
            self.refresh()

    def reuse(self):
        record = self._record()
        if record is not None:
            self.window.destroy()
            self.app.reuse_history(record)

    def export(self):
        try:
            records = self.store.search(self.query.get(), favourites=self.favourites.get(),
                                        kind="word" if self.kind.get() == "生词卡" else None, limit=MAX_HISTORY)
        except OSError as error:
            self._message(str(error), error=True)
            return
        if not records:
            self._message("暂无可导出的记录。")
            return
        destination = filedialog.asksaveasfilename(
            parent=self.window, title="导出当前筛选的记录", initialfile="蓝羽翻译记录.json",
            defaultextension=".json", filetypes=[("JSON（保留文字格式）", "*.json"), ("CSV 表格", "*.csv")],
        )
        if not destination:
            return
        try:
            _write_export(destination, records)
        except (OSError, ValueError):
            self._message("无法导出记录，请检查保存位置。", error=True)
        else:
            self._message(f"已导出 {len(records)} 条记录。")

    def _destroyed(self, event):
        if event.widget is self.window and self._search_job is not None:
            self.window.after_cancel(self._search_job)
            self._search_job = None

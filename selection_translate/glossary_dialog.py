"""Edit the local glossary in the application's Windows theme."""

import tkinter as tk
from tkinter import ttk

from glossary import Glossary, GlossaryEntry, MAX_ENTRIES, MAX_TERM_LENGTH, save_glossary
from translation_backend import TARGET_LANGUAGES


_ALL_LANGUAGES = "全部目标语言"


def open_glossary_dialog(app, glossary, on_saved):
    """Open a modal editor and notify the app only after persisting changes."""
    ui, colors, px = app.ui, app.colors, app._px
    window = tk.Toplevel(app.root, bg=colors["base"])
    window.withdraw()
    window.title("术语表")
    window.transient(app.root)
    entries = list(glossary.entries)
    languages = {
        _ALL_LANGUAGES: "",
        **{label: code for code, label in TARGET_LANGUAGES.items() if code != "auto"},
    }
    labels = {code: label for label, code in languages.items()}
    editing = None

    body = tk.Frame(window, bg=colors["base"])
    body.pack(fill="both", expand=True, padx=px(17), pady=px(12))
    ui.label(body, "术语表", size=17, bold=True).pack(anchor="w")
    ui.label(body, "译法留空时保留原文。", color=colors["muted"], size=9).pack(
        anchor="w", pady=(px(4), px(10)),
    )

    listing = tk.Frame(body, bg=colors["base"])
    listing.pack(fill="both", expand=True)
    table = ttk.Treeview(
        listing, columns=("source", "translation", "language"), show="headings",
        height=6, selectmode="browse", style="Glossary.Treeview",
    )
    for column, title, width in (
        ("source", "原文", 171), ("translation", "固定译法", 171), ("language", "目标语言", 112),
    ):
        table.heading(column, text=title, anchor="w")
        table.column(column, width=px(width), minwidth=px(70), anchor="w")
    scroll = ttk.Scrollbar(listing, orient="vertical", command=table.yview, style="Win.Vertical.TScrollbar")
    table.configure(yscrollcommand=scroll.set)
    scroll.pack(side="right", fill="y")
    table.pack(side="left", fill="both", expand=True)

    editor = tk.Frame(body, bg=colors["base"])
    editor.pack(fill="x", pady=(px(10), 0))
    editor.columnconfigure(0, weight=1)
    editor.columnconfigure(1, weight=1)
    source = tk.StringVar(window)
    translation = tk.StringVar(window)
    language = tk.StringVar(window, value=TARGET_LANGUAGES["zh"])
    protect = tk.BooleanVar(window, value=glossary.protect_literals)
    fields = []
    for column, (title, variable) in enumerate((("原文", source), ("固定译法", translation))):
        ui.label(editor, title, bold=True, size=9).grid(row=0, column=column, sticky="w")
        field = tk.Entry(
            editor, textvariable=variable, width=15, font=(ui.font, 10), relief="flat", bd=0,
            bg=colors["surface"], fg=colors["ink"], insertbackground=colors["ink"],
            selectbackground=colors["selection"], selectforeground=colors["selection_ink"],
            highlightbackground=colors["border"], highlightcolor=colors["accent"], highlightthickness=1,
        )
        field.grid(
            row=1, column=column, sticky="ew", padx=(0, px(9)), pady=(px(4), 0), ipady=px(4),
        )
        fields.append(field)
    ui.label(editor, "目标语言", bold=True, size=9).grid(row=0, column=2, sticky="w")
    ttk.Combobox(
        editor, textvariable=language, values=tuple(languages), state="readonly",
        width=12, height=10, style="Win.TCombobox", font=(ui.font, 10),
    ).grid(row=1, column=2, sticky="ew", pady=(px(4), 0))

    status = ui.label(body, "", color=colors["error"], size=9)
    status.configure(anchor="w", justify="left")

    def refresh_table():
        table.delete(*table.get_children())
        for index, entry in enumerate(entries):
            table.insert(
                "", "end", iid=str(index),
                values=(entry.source, entry.translation or "保留原文", labels.get(entry.target, entry.target)),
            )

    def clear_editor():
        nonlocal editing
        editing = None
        selected = table.selection()
        if selected:
            table.selection_remove(*selected)
        source.set("")
        translation.set("")
        status.configure(text="")
        fields[0].focus_set()

    def select_entry(_event):
        nonlocal editing
        selected = table.selection()
        if selected:
            editing = int(selected[0])
            entry = entries[editing]
            source.set(entry.source)
            translation.set(entry.translation)
            language.set(labels.get(entry.target, entry.target))
            status.configure(text="")

    def apply_entry():
        text, value = source.get().strip(), translation.get().strip()
        target = languages.get(language.get())
        if not text:
            status.configure(text="请输入原文词语。")
            return False
        if max(len(text), len(value)) > MAX_TERM_LENGTH or any(ord(c) < 32 for c in text + value):
            status.configure(text=f"每个词语最多 {MAX_TERM_LENGTH} 字，不能包含制表符或换行。")
            return False
        if target is None:
            status.configure(text="请选择有效的目标语言。")
            return False
        existing = next(
            (index for index, entry in enumerate(entries)
             if entry.source.casefold() == text.casefold() and entry.target == target),
            None,
        )
        if editing is not None and existing is not None and existing != editing:
            status.configure(text="这个原文词语和目标语言已有条目。")
            return False
        index = editing if editing is not None else existing
        entry = GlossaryEntry(text, value, target)
        if index is not None:
            entries[index] = entry
        elif len(entries) < MAX_ENTRIES:
            entries.append(entry)
        else:
            status.configure(text=f"术语表最多可保存 {MAX_ENTRIES} 个条目。")
            return False
        clear_editor()
        refresh_table()
        return True

    def remove_entry():
        if editing is not None:
            del entries[editing]
            clear_editor()
            refresh_table()

    def save():
        if (source.get().strip() or translation.get().strip() or editing is not None) and not apply_entry():
            return
        updated = Glossary(tuple(entries), protect.get())
        try:
            save_glossary(updated)
        except OSError:
            status.configure(text="无法保存术语表，请检查应用数据目录。")
            return
        on_saved(updated)
        window.destroy()

    actions = tk.Frame(body, bg=colors["base"])
    actions.pack(fill="x", pady=(px(7), px(6)))
    ui.button(actions, "新建", clear_editor, primary=False, compact=True).pack(side="left")
    ui.button(actions, "添加或更新", apply_entry, primary=False, compact=True).pack(side="left", padx=px(6))
    ui.button(actions, "删除所选", remove_entry, primary=False, compact=True).pack(side="left")
    ttk.Checkbutton(
        body, variable=protect, text="自动保留行内代码、常见命令和文件名", style="Win.TCheckbutton",
    ).pack(anchor="w")
    footer = tk.Frame(body, bg=colors["base"])
    footer.pack(fill="x", pady=(px(10), 0))
    ui.button(footer, "保存", save).pack(side="right")
    ui.button(footer, "取消", window.destroy, primary=False).pack(side="right", padx=(px(5), px(7)))
    status.pack(in_=footer, side="left", fill="x", expand=True)
    table.bind("<<TreeviewSelect>>", select_entry)
    window.bind("<Escape>", lambda _event: window.destroy())
    refresh_table()

    window.update_idletasks()
    width, height = window.winfo_reqwidth(), window.winfo_reqheight()
    x = app.root.winfo_rootx() + (app.root.winfo_width() - width) // 2
    y = app.root.winfo_rooty() + (app.root.winfo_height() - height) // 2
    window.geometry(f"{width}x{height}+{x}+{y}")
    window.minsize(width, height)
    window.deiconify()
    window.wait_visibility()
    ui.decorate(window)
    window.grab_set()
    fields[0].focus_set()
    return window

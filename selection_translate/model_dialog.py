"""Edit the translation prompt of the active model configuration."""

from dataclasses import replace
import tkinter as tk
from tkinter import ttk

from monitor_dpi import monitor_at
from translation_prompt import DEFAULT_PROMPT_TEMPLATE, validate_prompt_template


_BUNDLED = "Hy-MT2-1.8B（默认）"


def _local_model_choices(directory, bundled):
    try:
        models = [path for path in directory.iterdir()
                  if path != bundled and path.suffix.casefold() == ".gguf" and path.is_file()]
    except OSError:
        models = []
    return {_BUNDLED: None, **{path.name: path for path in sorted(models, key=lambda path: path.name.casefold())}}


def open_prompt_dialog(app):
    ui, colors, px = app.ui, app.colors, app._px
    settings = app.model_settings
    window = tk.Toplevel(app.root, bg=colors["base"])
    window.withdraw()
    window.title("翻译提示词模板")
    window.transient(app.root)
    body = tk.Frame(window, bg=colors["base"], padx=px(20), pady=px(15))
    body.pack(fill="both", expand=True)

    prompt_heading = tk.Frame(body, bg=colors["base"])
    prompt_heading.pack(fill="x", pady=(0, px(4)))
    ui.label(prompt_heading, "翻译提示词模板", bold=True).pack(side="left")
    ui.label(
        body, "保留 {text}（原文）和 {target_language}（目标语言）。写 {{ 或 }} 可保留字面花括号。",
        size=9, color=colors["muted"],
    ).pack(anchor="w", pady=(0, px(6)))

    editor = tk.Frame(body, bg=colors["base"])
    editor.pack(fill="both", expand=True)
    prompt = tk.Text(
        editor, width=52, height=6, wrap="word", undo=True, bg=colors["surface"], fg=colors["ink"],
        insertbackground=colors["ink"], selectbackground=colors["selection"], selectforeground=colors["selection_ink"],
        font=(ui.font, 10), relief="flat", bd=0, highlightthickness=1, highlightbackground=colors["border"],
        highlightcolor=colors["accent"], padx=px(8), pady=px(6),
    )
    scroll = ttk.Scrollbar(editor, orient="vertical", command=prompt.yview)
    prompt.configure(yscrollcommand=scroll.set)
    scroll.pack(side="right", fill="y")
    prompt.pack(side="left", fill="both", expand=True)
    prompt.insert("1.0", settings.prompt_template or DEFAULT_PROMPT_TEMPLATE)
    prompt.edit_reset()

    def reset_prompt():
        prompt.edit_separator()
        prompt.delete("1.0", "end")
        prompt.insert("1.0", DEFAULT_PROMPT_TEMPLATE)
        prompt.edit_separator()
        status.configure(text="")

    ui.button(prompt_heading, "恢复默认模板", reset_prompt, primary=False, compact=True).pack(side="right")

    status = ui.label(body, "", size=9, color=colors["error"])
    status.configure(anchor="w", justify="left", wraplength=px(514))
    status.pack(fill="x", pady=(px(6), 0))

    def set_status(message, color="error"):
        status.configure(text=message, fg=colors[color])

    def save():
        try:
            template = validate_prompt_template(prompt.get("1.0", "end-1c"))
        except ValueError as error:
            set_status(str(error))
            prompt.focus_set()
            return
        template = None if template == DEFAULT_PROMPT_TEMPLATE else template
        try:
            app.apply_model_settings(replace(app.model_settings, prompt_template=template))
        except OSError:
            set_status("无法保存提示词模板，请检查应用数据目录。")
        except (ValueError, RuntimeError) as error:
            set_status(str(error))
        else:
            window.destroy()

    actions = tk.Frame(body, bg=colors["base"])
    actions.pack(fill="x", pady=(px(3), 0))
    ui.button(actions, "保存", save, compact=True).pack(side="right")
    ui.button(actions, "取消", window.destroy, primary=False, compact=True).pack(side="right", padx=px(7))
    window.bind("<Escape>", lambda _event: window.destroy())

    window.update_idletasks()
    width, height = max(px(550), window.winfo_reqwidth()), window.winfo_reqheight()
    center = (app.root.winfo_rootx() + app.root.winfo_width() // 2,
              app.root.winfo_rooty() + app.root.winfo_height() // 2)
    x, y = center[0] - width // 2, center[1] - height // 2
    monitor = monitor_at(center)
    if monitor:
        work = monitor.work
        x = max(work.left, min(x, work.right - width))
        y = max(work.top, min(y, work.bottom - height))
    window.geometry(f"{width}x{height}+{x}+{y}")
    window.minsize(width, height)
    window.deiconify()
    window.wait_visibility()
    ui.decorate(window)
    window.grab_set()
    prompt.focus_set()
    return window

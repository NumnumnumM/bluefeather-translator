"""A themed name editor for saved translation configurations."""

import tkinter as tk

from model_profiles import validate_profile_name
from monitor_dpi import monitor_at


def open_profile_name_dialog(app, title, initial, on_submit):
    ui, colors, px = app.ui, app.colors, app._px
    window = tk.Toplevel(app.root, bg=colors["base"])
    window.withdraw()
    window.title(title)
    window.transient(app.root)
    body = tk.Frame(window, bg=colors["base"], padx=px(20), pady=px(16))
    body.pack(fill="both", expand=True)
    ui.label(body, "配置名称", bold=True).pack(anchor="w", pady=(0, px(7)))
    variable = tk.StringVar(window, initial)
    entry = tk.Entry(
        body, textvariable=variable, font=(ui.font, 10), bg=colors["surface"], fg=colors["ink"],
        insertbackground=colors["ink"], selectbackground=colors["selection"],
        selectforeground=colors["selection_ink"], relief="flat", highlightthickness=1,
        highlightbackground=colors["border"], highlightcolor=colors["accent"],
    )
    entry.pack(fill="x", ipady=px(6))
    status = ui.label(body, "", size=9, color=colors["error"])
    status.configure(anchor="w", justify="left", wraplength=px(340))
    status.pack(fill="x", pady=(px(5), px(7)))

    def submit(_event=None):
        try:
            name = validate_profile_name(variable.get())
            on_submit(name)
        except (ValueError, OSError, RuntimeError) as error:
            status.configure(text=str(error) if not isinstance(error, OSError) else "无法保存配置，请检查应用数据目录。")
            entry.focus_set()
        else:
            window.destroy()

    actions = tk.Frame(body, bg=colors["base"])
    actions.pack(fill="x")
    ui.button(actions, "保存", submit, compact=True).pack(side="right")
    ui.button(actions, "取消", window.destroy, primary=False, compact=True).pack(side="right", padx=px(7))
    window.bind("<Return>", submit)
    window.bind("<Escape>", lambda _event: window.destroy())
    window.update_idletasks()
    width, height = px(385), window.winfo_reqheight()
    center = (app.root.winfo_rootx() + app.root.winfo_width() // 2,
              app.root.winfo_rooty() + app.root.winfo_height() // 2)
    x, y = center[0] - width // 2, center[1] - height // 2
    monitor = monitor_at(center)
    if monitor:
        work = monitor.work
        x = max(work.left, min(x, work.right - width))
        y = max(work.top, min(y, work.bottom - height))
    window.geometry(f"{width}x{height}+{x}+{y}")
    window.resizable(False, False)
    window.deiconify()
    window.wait_visibility()
    ui.decorate(window)
    window.grab_set()
    entry.focus_set()
    entry.select_range(0, "end")
    return window

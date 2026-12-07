"""Show application identity and bundled component sources in Settings."""

import os
import tkinter as tk
from tkinter import ttk

from release_info import APP_VERSION, AUTHOR, COMPONENTS, CONTACT_EMAIL, PRODUCT_NAME


def build_about_content(body, app):
    ui, colors, px = app.ui, app.colors, app._px

    heading = ttk.Frame(body, style="Win.Card.TFrame", padding=(px(14), px(10)))
    heading.pack(fill="x")
    identity_icon = ui.icons.image("brand", px(38))
    tk.Label(heading, image=identity_icon, bg=colors["surface"], bd=0).pack(side="left", padx=(0, px(11)))
    ui.label(heading, f"v{APP_VERSION}", color=colors["muted"], bg=colors["surface"], size=9).pack(side="right")
    ui.label(heading, PRODUCT_NAME, size=16, bold=True, bg=colors["surface"]).pack(anchor="w")
    ui.label(heading, f"作者  {AUTHOR}", size=9, color=colors["muted"],
             bg=colors["surface"]).pack(anchor="w", pady=(px(2), 0))

    identity = ttk.Frame(body, style="Win.Card.TFrame", padding=(px(12), px(8)))
    identity.pack(fill="x", pady=(px(10), px(14)))
    contact = tk.Frame(identity, bg=colors["surface"])
    contact.pack(fill="x")
    ui.label(contact, f"联系邮箱  {CONTACT_EMAIL}", size=9, bg=colors["surface"]).pack(side="left")

    def open_location(location):
        try:
            os.startfile(str(location))
        except OSError:
            status.configure(text="无法打开此位置。")
        else:
            status.configure(text="")

    def copy_contact():
        try:
            body.clipboard_clear()
            body.clipboard_append(CONTACT_EMAIL)
        except tk.TclError:
            status.configure(text="无法复制邮箱，请再试一次。")
        else:
            copy_button.configure(text="已复制")
            status.configure(text="")

    copy_button = ui.button(contact, "复制邮箱", copy_contact, primary=False, compact=True)
    copy_button.pack(side="right", padx=(px(12), 0))

    ui.label(body, "第三方组件", bold=True).pack(anchor="w", pady=(0, px(5)))
    components = ttk.Frame(body, style="Win.Card.TFrame", padding=(px(12), px(3)))
    components.pack(fill="x")
    for index, (role, name, license_text, source) in enumerate(COMPONENTS):
        if index:
            tk.Frame(components, bg=colors["border"], height=max(1, px(1))).pack(fill="x")
        row = tk.Frame(components, bg=colors["surface"])
        row.pack(fill="x", pady=px(6))
        ui.button(row, "查看来源", lambda url=source: open_location(url),
                  primary=False, compact=True).pack(side="right", padx=(px(14), 0))
        ui.label(row, name, size=10, bold=True, bg=colors["surface"]).pack(anchor="w")
        ui.label(row, f"{role} · {license_text}", size=9, color=colors["muted"],
                 bg=colors["surface"]).pack(anchor="w", pady=(px(2), 0))

    footer = tk.Frame(body, bg=colors["base"])
    footer.pack(fill="x", pady=(px(12), 0))
    ui.button(footer, "组件许可", lambda: open_location(app.engine.directory / "licenses"),
              primary=False, compact=True).pack(side="left", padx=(0, px(6)))
    ui.button(footer, "OCR 许可", lambda: open_location(app.engine.directory / "ocr" / "licenses"),
              primary=False, compact=True).pack(side="left")
    status = ui.label(footer, "", size=9, color=colors["error"])
    status.pack(side="left", padx=(px(7), 0))

"""Shared cards and labels for the settings pages."""

from tkinter import ttk


def settings_card(parent, app, *, padding=(16, 12)):
    return ttk.Frame(parent, style="Win.Card.TFrame", padding=tuple(map(app._px, padding)))


def settings_label(parent, app, text, *, size=10, bold=False, muted=False, card=False, latin=False):
    colors = app.colors
    return app.ui.label(
        parent, text, size=size, bold=bold, latin=latin,
        color=colors["muted"] if muted else colors["ink"],
        bg=colors["surface"] if card else colors["base"],
    )

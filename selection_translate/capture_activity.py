"""Draw the screenshot popup's progress track and animate its status copy."""

import math
import time
import tkinter as tk

from motion import FRAME_MS, mix_color


class CaptureActivity(tk.Canvas):
    def __init__(self, parent, colors, family, *, motion):
        super().__init__(parent, background=colors["surface"], highlightthickness=0, borderwidth=0, takefocus=False)
        self._family = family
        self._motion = motion
        self._surface = colors["surface"]
        self._ink = colors["ink"]
        self._dpi = 96
        self._rail = self.create_line(0, 0, 0, 0, capstyle="round", fill=colors["border"])
        self._segment = self.create_line(0, 0, 0, 0, capstyle="round", fill=colors["accent"])
        self._labels = [self.create_text(0, 0, anchor="w", fill=colors["ink"]) for _ in range(2)]
        self._timer = None
        self._running = False
        self._message = self._shown = self._pending = ""
        self._sweep_start = self._transition_start = 0.0
        self.bind("<Configure>", lambda _event: self._draw(time.monotonic()))
        self.bind("<Destroy>", lambda _event: self._stop())
        self.set_dpi(96)

    def _px(self, value):
        return round(value * self._dpi / 96)

    def refresh_theme(self, colors):
        self._surface = colors["surface"]
        self._ink = colors["ink"]
        self.configure(background=self._surface)
        self.itemconfigure(self._rail, fill=colors["border"])
        self.itemconfigure(self._segment, fill=colors["accent"])
        if not self._transition_start:
            self.itemconfigure(self._labels[0], fill=self._ink)
        self._draw(time.monotonic())

    def set_dpi(self, dpi):
        self._dpi = dpi
        for label in self._labels:
            self.itemconfigure(label, font=(self._family, -max(1, round(10 * dpi / 72))))
        for item in (self._rail, self._segment):
            self.itemconfigure(item, width=max(2, self._px(4)))

    def show(self):
        if not self._running:
            self._running = True
            self._sweep_start = time.monotonic()
            self.place(relwidth=1, relheight=1)
            tk.Misc.tkraise(self)
            self._tick()

    def present(self, message):
        if self._transition_start:
            self._pending = message if message != self._message else ""
            return
        if message == self._message:
            return

        now = time.monotonic()
        self._message = message
        if self._motion and self._shown:
            self._transition_start = now
            self.itemconfigure(self._labels[1], text=message)
        else:
            self._settle()
        self._draw(now)

    def hide(self):
        self._stop()
        self.place_forget()
        self._message = self._pending = ""
        self._settle()

    def _stop(self):
        self._running = False
        if self._timer is not None:
            self.after_cancel(self._timer)
            self._timer = None

    def _settle(self):
        self._shown = self._message
        self._transition_start = 0.0
        self.itemconfigure(self._labels[0], text=self._shown, fill=self._ink)
        self.itemconfigure(self._labels[1], text="")

    def _tick(self):
        self._timer = None
        if self._running:
            self._draw(time.monotonic())
            if self._motion:
                self._timer = self.after(FRAME_MS, self._tick)

    def _draw(self, now):
        if not self._running:
            return
        inset = max(1, self._px(2))
        width = max(1, self.winfo_width() - 2 * inset)
        y = self._px(42)
        sweep = (1 - math.cos((now - self._sweep_start) * math.tau / 1.65)) / 2 if self._motion else 0.14
        size = width * (0.26 + 0.24 * sweep * (1 - sweep))
        start = inset + (width - size) * sweep
        self.coords(self._rail, inset, y, inset + width, y)
        self.coords(self._segment, start, y, start + size, y)

        if not self._transition_start:
            self.coords(self._labels[0], inset, self._px(15))
            return

        elapsed = (now - self._transition_start) / 0.17
        if elapsed >= 1:
            self._settle()
            self.coords(self._labels[0], inset, self._px(15))
            if self._pending:
                message, self._pending = self._pending, ""
                self.present(message)
            return

        phase = elapsed * elapsed * (3 - 2 * elapsed)
        # The labels pass on separate baselines while one fades into the next.
        self.coords(self._labels[0], inset, self._px(15 - 18 * phase))
        self.coords(self._labels[1], inset, self._px(33 - 18 * phase))
        for label, contrast in zip(self._labels, (1 - phase, phase), strict=True):
            self.itemconfigure(label, fill=mix_color(self._surface, self._ink, contrast))

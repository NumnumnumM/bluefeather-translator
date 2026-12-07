"""Short, time-based Tk transitions that respect the system motion setting."""

import time


FRAME_MS = 16


def mix_color(background, foreground, amount):
    channels = zip(bytes.fromhex(background[1:]), bytes.fromhex(foreground[1:]), strict=True)
    return "#%02x%02x%02x" % tuple(round(a + (b - a) * amount) for a, b in channels)


class Animation:
    def __init__(self, widget):
        self.widget = widget
        self._timer = None
        widget.bind("<Destroy>", self._on_destroy, add="+")

    def start(self, draw, *, duration):
        self.cancel()
        self._step(draw, duration / 1000, time.monotonic())

    def _step(self, draw, duration, started):
        self._timer = None
        elapsed = min(1.0, (time.monotonic() - started) / duration)
        draw(1 - (1 - elapsed) ** 3)
        if elapsed < 1:
            self._timer = self.widget.after(FRAME_MS, self._step, draw, duration, started)

    def cancel(self):
        if self._timer is not None:
            self.widget.after_cancel(self._timer)
            self._timer = None

    def _on_destroy(self, event):
        if event.widget is self.widget:
            self.cancel()


class WindowFade:
    def __init__(self, window, *, enabled):
        self.window = window
        self.enabled = enabled
        self._animation = Animation(window)

    def show(self):
        if self.enabled:
            self.window.attributes("-alpha", 0.82)
        self.window.deiconify()
        if self.enabled:
            self._animation.start(self._draw, duration=120)

    def _draw(self, phase):
        self.window.attributes("-alpha", 0.82 + 0.18 * phase)

    def reset(self):
        self._animation.cancel()
        if self.enabled:
            self.window.attributes("-alpha", 1.0)


class PageReveal:
    def __init__(self, host, *, distance, enabled):
        self.host = host
        self.page = None
        self._foreground = None
        self._idle = None
        self.distance = distance
        self.enabled = enabled
        self._animation = Animation(host)
        host.bind("<Destroy>", self._on_destroy, add="+")

    def show(self, page, *, animate=True):
        if self.page is page:
            return
        self._animation.cancel()
        self._cancel_idle()
        self.page = page
        previous = self._foreground
        if previous is None:
            page.place(relwidth=1, relheight=1)
            self._foreground = page
            return
        if previous is page:
            self._finish()
            return

        # The current page covers the host while Tk maps the incoming page at idle.
        previous.place_configure(y=0)
        page.lower(previous)
        slide = self.enabled and animate and self.host.winfo_viewable()
        page.place(relwidth=1, relheight=1, y=self.distance if slide else 0)
        self._idle = self.host.after_idle(self._reveal, previous, slide)

    def _reveal(self, previous, slide):
        self._idle = None
        self.page.lift()
        self._foreground = self.page
        focus = self.host.tk.call("focus", "-displayof", self.host._w)
        if focus == str(previous) or str(focus).startswith(f"{previous}."):
            self.page.focus_set()
        if slide:
            self._animation.start(self._draw, duration=130)
        else:
            self._finish()

    def _draw(self, phase):
        if phase == 1:
            self._finish()
        else:
            self.page.place_configure(y=round(self.distance * (1 - phase)))

    def _finish(self):
        self.page.place_configure(y=0)
        self._idle = self.host.after_idle(self._hide_inactive)

    def _hide_inactive(self):
        self._idle = None
        for page in self.host.place_slaves():
            if page is not self.page:
                page.place_forget()

    def _cancel_idle(self):
        if self._idle is not None:
            self.host.after_cancel(self._idle)
            self._idle = None

    def _on_destroy(self, event):
        if event.widget is self.host:
            self._cancel_idle()

"""Select and capture physical pixels from the Windows virtual desktop."""

import ctypes
from ctypes import wintypes
from dataclasses import dataclass
import struct
import tkinter as tk


_USER = ctypes.WinDLL("user32", use_last_error=True)
_GDI = ctypes.WinDLL("gdi32", use_last_error=True)
_MONITOR_CALLBACK = ctypes.WINFUNCTYPE(
    wintypes.BOOL, wintypes.HMONITOR, wintypes.HDC, ctypes.POINTER(wintypes.RECT), wintypes.LPARAM,
)


def _bind(library, name, result, *args):
    function = getattr(library, name)
    function.argtypes = args
    function.restype = result
    return function


_enum_monitors = _bind(_USER, "EnumDisplayMonitors", wintypes.BOOL, wintypes.HDC, ctypes.c_void_p,
                       _MONITOR_CALLBACK, wintypes.LPARAM)
_cursor = _bind(_USER, "GetCursorPos", wintypes.BOOL, ctypes.POINTER(wintypes.POINT))
_ancestor = _bind(_USER, "GetAncestor", wintypes.HWND, wintypes.HWND, wintypes.UINT)
_place = _bind(_USER, "SetWindowPos", wintypes.BOOL, wintypes.HWND, wintypes.HWND,
               ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int, wintypes.UINT)
_get_dc = _bind(_USER, "GetDC", wintypes.HDC, wintypes.HWND)
_release_dc = _bind(_USER, "ReleaseDC", ctypes.c_int, wintypes.HWND, wintypes.HDC)
_make_dc = _bind(_GDI, "CreateCompatibleDC", wintypes.HDC, wintypes.HDC)
_delete_dc = _bind(_GDI, "DeleteDC", wintypes.BOOL, wintypes.HDC)
_delete_object = _bind(_GDI, "DeleteObject", wintypes.BOOL, wintypes.HGDIOBJ)
_select_object = _bind(_GDI, "SelectObject", wintypes.HGDIOBJ, wintypes.HDC, wintypes.HGDIOBJ)
_make_bitmap = _bind(_GDI, "CreateDIBSection", wintypes.HBITMAP, wintypes.HDC, ctypes.c_void_p,
                     wintypes.UINT, ctypes.POINTER(ctypes.c_void_p), wintypes.HANDLE, wintypes.DWORD)
_blit = _bind(_GDI, "BitBlt", wintypes.BOOL, wintypes.HDC, ctypes.c_int, ctypes.c_int,
              ctypes.c_int, ctypes.c_int, wintypes.HDC, ctypes.c_int, ctypes.c_int, wintypes.DWORD)
_gdi_flush = _bind(_GDI, "GdiFlush", wintypes.BOOL)
_CAPTURE_SCREEN = 0x00CC0020 | 0x40000000  # SRCCOPY | CAPTUREBLT
_MAX_PIXELS = 24_000_000
_MAX_SNAPSHOT_PIXELS = 48_000_000
_MIN_REGION = 8
_BMP_HEADER_SIZE = 54


@dataclass(frozen=True, slots=True)
class Bounds:
    left: int
    top: int
    right: int
    bottom: int

    @property
    def width(self):
        return self.right - self.left

    @property
    def height(self):
        return self.bottom - self.top

    def contains(self, point):
        x, y = point
        return self.left <= x < self.right and self.top <= y < self.bottom


def cursor_position():
    point = wintypes.POINT()
    if not _cursor(ctypes.byref(point)):
        raise OSError("无法获取鼠标位置。")
    return point.x, point.y


def _monitor_bounds():
    monitors = []

    @_MONITOR_CALLBACK
    def collect(_monitor, _dc, bounds, _context):
        rectangle = bounds.contents
        monitors.append(Bounds(rectangle.left, rectangle.top, rectangle.right, rectangle.bottom))
        return True

    if not _enum_monitors(None, None, collect, 0) or not monitors:
        raise OSError("无法获取显示器范围。")
    return monitors


def _bitmap_header(bounds):
    width, height = bounds.width, bounds.height
    if min(width, height) < 1 or width * height > _MAX_PIXELS:
        raise OSError("截图范围过大，请分区域框选。")
    size = width * height * 4
    header = struct.pack("<IiiHHIIiiII", 40, width, -height, 1, 32, 0, size, 0, 0, 0, 0)
    prefix = struct.pack("<2sIHHI", b"BM", _BMP_HEADER_SIZE + size, 0, 0, _BMP_HEADER_SIZE)
    return prefix, header, size


def capture_bmp(bounds):
    """Capture one screen rectangle in memory as a top-down 32-bit bitmap."""
    width, height = bounds.width, bounds.height
    prefix, header, size = _bitmap_header(bounds)
    source = _get_dc(None)
    if not source:
        raise OSError("无法访问屏幕进行截图。")
    target = bitmap = previous = None
    try:
        target = _make_dc(source)
        pixels = ctypes.c_void_p()
        if target:
            bitmap = _make_bitmap(target, header, 0, ctypes.byref(pixels), None, 0)
        if bitmap and pixels.value:
            previous = _select_object(target, bitmap)
        if not previous or not _blit(target, 0, 0, width, height, source, bounds.left, bounds.top, _CAPTURE_SCREEN):
            raise OSError("无法捕获所选屏幕区域。")
        _gdi_flush()
        return prefix + header + ctypes.string_at(pixels, size)
    finally:
        if previous:
            _select_object(target, previous)
        if bitmap:
            _delete_object(bitmap)
        if target:
            _delete_dc(target)
        _release_dc(None, source)


def snapshot_displays():
    """Keep the pixels visible before the selector takes foreground focus."""
    monitors = _monitor_bounds()
    sizes = [monitor.width * monitor.height for monitor in monitors]
    if max(sizes) > _MAX_PIXELS or sum(sizes) > _MAX_SNAPSHOT_PIXELS:
        return ()
    try:
        return tuple((monitor, capture_bmp(monitor)) for monitor in monitors)
    except (OSError, MemoryError):
        return ()


def crop_snapshot(snapshots, bounds):
    prefix, header, size = _bitmap_header(bounds)
    pixels = bytearray(b"\xff") * size
    for monitor, bitmap in snapshots:
        left, top = max(monitor.left, bounds.left), max(monitor.top, bounds.top)
        right, bottom = min(monitor.right, bounds.right), min(monitor.bottom, bounds.bottom)
        if left >= right or top >= bottom:
            continue
        row_size = (right - left) * 4
        source = memoryview(bitmap)
        for row in range(top, bottom):
            start = _BMP_HEADER_SIZE + ((row - monitor.top) * monitor.width + left - monitor.left) * 4
            destination = ((row - bounds.top) * bounds.width + left - bounds.left) * 4
            pixels[destination:destination + row_size] = source[start:start + row_size]
    return prefix + header + pixels


class ScreenRegion:
    """Temporary monitor overlays for a single region selection."""

    def __init__(self, root, on_select, on_cancel):
        self.root = root
        self.on_select = on_select
        self.on_cancel = on_cancel
        self.overlays = []
        self.origin = None

    def show(self):
        position = cursor_position()
        focus = None
        for monitor in _monitor_bounds():
            window = tk.Toplevel(self.root)
            window.withdraw()
            window.title("截图翻译选区")
            window.overrideredirect(True)
            window.attributes("-topmost", True, "-alpha", 0.45)
            canvas = tk.Canvas(window, bg="#101820", highlightthickness=0, cursor="crosshair")
            canvas.pack(fill="both", expand=True)
            self.overlays.append((window, canvas, monitor))
            window.geometry(f"{monitor.width}x{monitor.height}+0+0")
            window.bind("<Escape>", self._cancel)
            window.bind("<Alt-F4>", self._cancel)
            window.protocol("WM_DELETE_WINDOW", self._cancel)
            canvas.bind("<ButtonPress-1>", self._press)
            canvas.bind("<B1-Motion>", self._drag)
            canvas.bind("<ButtonRelease-1>", self._release)
            canvas.bind("<ButtonPress-3>", self._cancel)
            window.deiconify()
            window.update_idletasks()
            handle = _ancestor(window.winfo_id(), 2) or window.winfo_id()  # GA_ROOT
            if not _place(handle, wintypes.HWND(-1), monitor.left, monitor.top, monitor.width, monitor.height, 0x0010):
                raise OSError("无法显示截图选区。")
            canvas.create_rectangle(monitor.width // 2 - 168, 18, monitor.width // 2 + 168, 60,
                                    outline="", fill="#15191f", tags="guide")
            canvas.create_text(monitor.width // 2, 39, text="拖动鼠标框选翻译区域 · Esc 取消",
                               fill="#ffffff", font=("Microsoft YaHei UI", -17), tags="guide")
            if monitor.contains(position):
                focus = window
        (focus or self.overlays[0][0]).focus_force()

    def _press(self, event):
        self.origin = (event.x_root, event.y_root)
        event.widget.focus_set()
        event.widget.grab_set()
        for _, canvas, _ in self.overlays:
            canvas.delete("guide")

    def _drag(self, event):
        if self.origin is None:
            return
        bounds = self._bounds((event.x_root, event.y_root))
        for _, canvas, monitor in self.overlays:
            canvas.delete("selection")
            canvas.create_rectangle(bounds.left - monitor.left, bounds.top - monitor.top,
                                    bounds.right - monitor.left, bounds.bottom - monitor.top,
                                    outline="#79deff", width=4, tags="selection")

    def _bounds(self, position):
        left, right = sorted((self.origin[0], position[0]))
        top, bottom = sorted((self.origin[1], position[1]))
        return Bounds(left, top, right, bottom)

    def _release(self, event):
        if self.origin is None:
            return
        position = (event.x_root, event.y_root)
        bounds = self._bounds(position)
        self.close()
        if min(bounds.width, bounds.height) < _MIN_REGION:
            self.on_cancel()
        else:
            self.on_select(bounds, position)

    def _cancel(self, _event=None):
        self.close()
        self.on_cancel()
        return "break"

    def close(self):
        for window, _, _ in self.overlays:
            window.destroy()
        self.overlays.clear()
        self.origin = None

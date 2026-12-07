"""Windows display geometry and pixel sizing for anchored popups."""

from dataclasses import dataclass
import ctypes
from ctypes import wintypes


BASE_DPI = 96
POINTS_PER_INCH = 72
MONITOR_DEFAULTTONEAREST = 2


class _MonitorInfo(ctypes.Structure):
    _fields_ = (
        ("size", wintypes.DWORD),
        ("bounds", wintypes.RECT),
        ("work", wintypes.RECT),
        ("flags", wintypes.DWORD),
    )


_user32 = ctypes.WinDLL("user32")
_shcore = ctypes.WinDLL("shcore")
_user32.MonitorFromPoint.argtypes = (wintypes.POINT, wintypes.DWORD)
_user32.MonitorFromPoint.restype = wintypes.HMONITOR
_user32.GetMonitorInfoW.argtypes = (wintypes.HMONITOR, ctypes.POINTER(_MonitorInfo))
_user32.GetMonitorInfoW.restype = wintypes.BOOL
_user32.GetDpiForSystem.argtypes = ()
_user32.GetDpiForSystem.restype = wintypes.UINT
_user32.GetDpiForWindow.argtypes = (wintypes.HWND,)
_user32.GetDpiForWindow.restype = wintypes.UINT
_shcore.GetScaleFactorForMonitor.argtypes = (wintypes.HMONITOR, ctypes.POINTER(ctypes.c_int))
_shcore.GetScaleFactorForMonitor.restype = ctypes.c_long


@dataclass(frozen=True)
class MonitorDisplay:
    work: wintypes.RECT
    dpi: int

    def px(self, value):
        """Convert device-independent UI dimensions to physical pixels."""
        return round(value * self.dpi / BASE_DPI)

    def font_pixels(self, points):
        """Give Tk a negative pixel font size to bypass global Tk scaling."""
        return -max(1, round(points * self.dpi / POINTS_PER_INCH))


def monitor_at(position):
    """Return the work area and effective DPI nearest a physical screen point."""
    monitor = _user32.MonitorFromPoint(wintypes.POINT(*position), MONITOR_DEFAULTTONEAREST)
    info = _MonitorInfo(size=ctypes.sizeof(_MonitorInfo))
    if not monitor or not _user32.GetMonitorInfoW(monitor, ctypes.byref(info)):
        return None

    scale = ctypes.c_int()
    # The shell supplies the monitor's percentage before a popup is mapped there.
    _shcore.GetScaleFactorForMonitor(monitor, ctypes.byref(scale))
    dpi = round(BASE_DPI * scale.value / 100) if scale.value > 0 else _user32.GetDpiForSystem()
    return MonitorDisplay(info.work, dpi or BASE_DPI)


def window_dpi(handle):
    """Return the DPI of a mapped HWND, or None if Windows cannot resolve it."""
    return _user32.GetDpiForWindow(handle) or None

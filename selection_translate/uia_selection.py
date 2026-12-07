"""Read the selection exposed by the foreground application's UI Automation provider."""

import ctypes
import time
import uuid
from ctypes import wintypes

from rich_text import RichText, StyleSpan
from translation_backend import MAX_DOCUMENT_CHARS


# Interface layouts from the Windows SDK's UIAutomationClient.h.
_CLSID_CUI_AUTOMATION8 = uuid.UUID("e22ad333-b25f-460c-83d0-0581107395c9")
_IID_IUI_AUTOMATION2 = uuid.UUID("34723aff-0c9d-49d0-9896-7ab52df8cd8a")
_IID_TEXT_PATTERN = uuid.UUID("32eba289-3583-42c9-9c59-3b6d9a1e9b6a")
_UIA_TEXT_PATTERN_ID = 10014
_CLSCTX_INPROC_SERVER = 1
_COINIT_MULTITHREADED = 0
_GA_ROOT = 2
_MAX_ANCESTORS = 24
_MAX_RANGES = 32
_MAX_FORMAT_RUNS = 48
_FORMAT_SECONDS = 0.40
_MAX_TEXT_UNITS = (MAX_DOCUMENT_CHARS + 1) * 2
_HRESULT = ctypes.c_long
_PTR = ctypes.c_void_p
_RANGE_START = 0
_RANGE_END = 1
_TEXT_UNIT_FORMAT = 1
_VT_I4 = 3
_VT_BOOL = 11
_VT_UNKNOWN = 13
_STYLE_ATTRIBUTES = (
    ("bold", 40007, _VT_I4, 600),       # UIA_FontWeightAttributeId
    ("italic", 40014, _VT_BOOL, 1),     # UIA_IsItalicAttributeId
    ("underline", 40030, _VT_I4, 1),    # UIA_UnderlineStyleAttributeId
)


class _VariantPayload(ctypes.Union):
    _fields_ = (
        ("integer", ctypes.c_long),
        ("boolean", ctypes.c_short),
        ("unknown", _PTR),
        ("record", _PTR * 2),  # The record member determines the size on x64.
    )


class _Variant(ctypes.Structure):
    _fields_ = (
        ("kind", wintypes.WORD),
        ("reserved", wintypes.WORD * 3),
        ("payload", _VariantPayload),
    )


def _bind(library, name, result, *arguments):
    function = getattr(library, name)
    function.restype = result
    function.argtypes = arguments
    return function


_ole = ctypes.WinDLL("ole32")
_oleaut = ctypes.WinDLL("oleaut32")
_user = ctypes.WinDLL("user32")
_uia = ctypes.WinDLL("uiautomationcore")
_co_init = _bind(_ole, "CoInitializeEx", _HRESULT, _PTR, wintypes.DWORD)
_co_uninit = _bind(_ole, "CoUninitialize", None)
_co_create = _bind(_ole, "CoCreateInstance", _HRESULT, _PTR, _PTR, wintypes.DWORD, _PTR, ctypes.POINTER(_PTR))
_bstr_len = _bind(_oleaut, "SysStringLen", wintypes.UINT, _PTR)
_bstr_free = _bind(_oleaut, "SysFreeString", None, _PTR)
_variant_clear = _bind(_oleaut, "VariantClear", _HRESULT, ctypes.POINTER(_Variant))
_get_mixed = _bind(_uia, "UiaGetReservedMixedAttributeValue", _HRESULT, ctypes.POINTER(_PTR))
_foreground_window = _bind(_user, "GetForegroundWindow", wintypes.HWND)
_window_at = _bind(_user, "WindowFromPhysicalPoint", wintypes.HWND, wintypes.POINT)
_ancestor_window = _bind(_user, "GetAncestor", wintypes.HWND, wintypes.HWND, wintypes.UINT)
_window_thread = _bind(
    _user, "GetWindowThreadProcessId", wintypes.DWORD, wintypes.HWND, ctypes.POINTER(wintypes.DWORD),
)


def _guid(value):
    return (ctypes.c_ubyte * 16).from_buffer_copy(value.bytes_le)


def _call(pointer, slot, result, *arguments):
    table = ctypes.cast(pointer, ctypes.POINTER(ctypes.POINTER(_PTR))).contents
    argument_types = (argument[0] for argument in arguments)
    values = (argument[1] for argument in arguments)
    method = ctypes.WINFUNCTYPE(result, _PTR, *argument_types)(table[slot])
    return method(pointer, *values)


def _get(pointer, slot, output_type, *arguments):
    output = output_type()
    status = _call(
        pointer, slot, _HRESULT, *arguments, (ctypes.POINTER(output_type), ctypes.byref(output)),
    )
    if status < 0:
        return None
    return output.value if hasattr(output, "value") else output


def _release(pointer):
    if pointer:
        _call(pointer, 2, wintypes.ULONG)  # IUnknown::Release


def _check(status, action):
    if status < 0:
        raise OSError(f"{action} (HRESULT 0x{status & 0xFFFFFFFF:08X})")


def _range_text(span, limit):
    value = _get(span, 12, _PTR, (ctypes.c_int, limit))  # GetText
    if not value:
        return "", 0
    try:
        size = min(_bstr_len(value), limit)
        text = ctypes.string_at(value, size * 2).decode("utf-16-le", errors="replace")
        return text, size
    finally:
        _bstr_free(value)


def _styles(span, mixed_value, deadline):
    styles = set()
    mixed = False
    for style, attribute, expected_kind, threshold in _STYLE_ATTRIBUTES:
        if time.monotonic() >= deadline:
            break
        variant = _Variant()
        try:
            status = _call(
                span, 9, _HRESULT, (ctypes.c_int, attribute),
                (ctypes.POINTER(_Variant), ctypes.byref(variant)),
            )  # GetAttributeValue
            if status < 0:
                continue
            if variant.kind == _VT_UNKNOWN:
                mixed |= bool(mixed_value and variant.payload.unknown == mixed_value)
            elif variant.kind == expected_kind:
                value = (bool(variant.payload.boolean) if expected_kind == _VT_BOOL
                         else variant.payload.integer)
                if value >= threshold:
                    styles.add(style)
        finally:
            _variant_clear(ctypes.byref(variant))
    return frozenset(styles), mixed


def _move_endpoint(span, endpoint, other, other_endpoint):
    return _call(
        span, 15, _HRESULT,
        (ctypes.c_int, endpoint), (_PTR, other), (ctypes.c_int, other_endpoint),
    ) >= 0  # MoveEndpointByRange


def _compare_endpoints(span, endpoint, other, other_endpoint):
    return _get(
        span, 5, ctypes.c_int,
        (ctypes.c_int, endpoint), (_PTR, other), (ctypes.c_int, other_endpoint),
    )  # CompareEndpoints


def _format_runs(span, content, mixed_value, uniform, deadline):
    cursor = _get(span, 3, _PTR)  # Clone
    if not cursor:
        return None
    try:
        if not _move_endpoint(cursor, _RANGE_END, span, _RANGE_START):
            return None
        offset = 0
        runs = []
        for _ in range(_MAX_FORMAT_RUNS):
            if time.monotonic() >= deadline:
                return None
            moved = _get(
                cursor, 14, ctypes.c_int, (ctypes.c_int, _RANGE_END),
                (ctypes.c_int, _TEXT_UNIT_FORMAT), (ctypes.c_int, 1),
            )  # MoveEndpointByUnit
            end = _compare_endpoints(cursor, _RANGE_END, span, _RANGE_END)
            if end is None:
                return None
            if not moved or end > 0:
                if not _move_endpoint(cursor, _RANGE_END, span, _RANGE_END):
                    return None
                end = 0
            piece, _ = _range_text(cursor, (len(content) - offset) * 2)
            piece = piece[:len(content) - offset]
            if not piece:
                return None
            start = content.find(piece, offset)
            # Providers can synthesize paragraph separators only for a spanning range.
            if start < 0 or content[offset:start].strip():
                return None
            styles, mixed = _styles(cursor, mixed_value, deadline)
            if mixed or time.monotonic() >= deadline:
                return None
            offset = start + len(piece)
            if styles or uniform:
                runs.append(StyleSpan(start, offset, styles | uniform))
            if offset == len(content) or end == 0:
                return runs if not content[offset:].strip() else None
            if not _move_endpoint(cursor, _RANGE_START, cursor, _RANGE_END):
                return None
        return None
    finally:
        _release(cursor)


def _range_styles(span, content, mixed_value, deadline):
    uniform, mixed = _styles(span, mixed_value, deadline)
    if mixed and time.monotonic() < deadline:
        runs = _format_runs(span, content, mixed_value, uniform, deadline)
        if runs is not None:
            return runs
    return [StyleSpan(0, len(content), uniform)] if uniform else []


def _selected_text(element, *, rich=False, mixed_value=None):
    text_iid = _guid(_IID_TEXT_PATTERN)
    pattern = _get(
        element, 14, _PTR, (ctypes.c_int, _UIA_TEXT_PATTERN_ID), (_PTR, ctypes.byref(text_iid)),
    )  # IUIAutomationElement::GetCurrentPatternAs
    if not pattern:
        return None

    ranges = None
    try:
        ranges = _get(pattern, 5, _PTR)  # IUIAutomationTextPattern::GetSelection
        if not ranges:
            return None
        count = _get(ranges, 3, ctypes.c_int)  # IUIAutomationTextRangeArray::get_Length
        parts, styles = [], []
        remaining = _MAX_TEXT_UNITS
        offset = 0
        deadline = time.monotonic() + _FORMAT_SECONDS
        for index in range(min(count or 0, _MAX_RANGES)):
            span = _get(ranges, 4, _PTR, (ctypes.c_int, index))
            if not span:
                continue
            try:
                content, size = _range_text(span, remaining)
                if content.strip():
                    if parts:
                        offset += 1  # The newline joining noncontiguous selections.
                    if rich and time.monotonic() < deadline:
                        styles.extend(
                            StyleSpan(offset + run.start, offset + run.end, run.styles)
                            for run in _range_styles(span, content, mixed_value, deadline)
                        )
                    parts.append(content)
                    offset += len(content)
                remaining -= size + 1
            finally:
                _release(span)
            if remaining <= 0:
                break
        # A collapsed selection is a zero-length range and produces no parts.
        if not parts:
            return None
        result = RichText("\n".join(parts), tuple(styles))
        if not rich:
            result = result.strip()
        return result.slice(0, MAX_DOCUMENT_CHARS + 1)
    finally:
        _release(ranges)
        _release(pattern)


class UIASelection:
    """A thread-affine UI Automation client. Open and use it on the worker thread."""

    def __enter__(self):
        _check(_co_init(None, _COINIT_MULTITHREADED), "无法初始化 Windows 辅助功能")
        automation = _PTR()
        self._automation = None
        self._walker = None
        self._mixed_value = None
        try:
            clsid = _guid(_CLSID_CUI_AUTOMATION8)
            iid = _guid(_IID_IUI_AUTOMATION2)
            _check(
                _co_create(
                    ctypes.byref(clsid), None, _CLSCTX_INPROC_SERVER, ctypes.byref(iid),
                    ctypes.byref(automation),
                ),
                "无法连接 Windows 辅助功能",
            )
            self._automation = automation.value
            _call(self._automation, 59, _HRESULT, (wintypes.BOOL, False))  # put_AutoSetFocus
            _call(self._automation, 61, _HRESULT, (wintypes.DWORD, 550))  # put_ConnectionTimeout
            _call(self._automation, 63, _HRESULT, (wintypes.DWORD, 550))  # put_TransactionTimeout
            self._walker = _get(self._automation, 16, _PTR)  # get_RawViewWalker
            if not self._walker:
                raise OSError("无法读取 Windows 辅助功能树")
            mixed = _PTR()
            if _get_mixed(ctypes.byref(mixed)) >= 0:
                self._mixed_value = mixed.value
        except Exception:
            self.__exit__(None, None, None)
            raise
        return self

    def __exit__(self, *_exc):
        _release(self._mixed_value)
        _release(self._walker)
        _release(self._automation)
        self._walker = None
        self._automation = None
        self._mixed_value = None
        _co_uninit()

    @staticmethod
    def _window_matches(window, point):
        if not window or _foreground_window() != window:
            return False
        hit = _window_at(point)
        return bool(hit and _ancestor_window(hit, _GA_ROOT) == window)

    def read(self, window: int, x: int, y: int) -> str | None:
        """Return selected text at a physical screen point in the current foreground window."""
        result = self._read(window, x, y, rich=False)
        return result.text if result else None

    def read_rich(self, window: int, x: int, y: int) -> RichText | None:
        """Return selected text and the inline styles exposed by its provider."""
        return self._read(window, x, y, rich=True)

    def _read(self, window, x, y, *, rich):
        point = wintypes.POINT(x, y)
        if not self._window_matches(window, point):
            return None

        element = _get(self._automation, 7, _PTR, (wintypes.POINT, point))  # ElementFromPoint
        text, password = self._from_point(element, window, rich=rich)
        if not text and not password and self._window_matches(window, point):
            text = self._from_focus(window, point, rich=rich)
        return text if text and self._window_matches(window, point) else None

    def _from_point(self, element, window, *, rich):
        # Page text often leaves keyboard focus in browser chrome. Walk from the hit
        # element to the nearest document/edit provider in the foreground window.
        deadline = time.monotonic() + 0.8
        try:
            for _ in range(_MAX_ANCESTORS):
                if not element or _foreground_window() != window or time.monotonic() > deadline:
                    break
                native = _get(element, 36, wintypes.HWND)  # get_CurrentNativeWindowHandle
                if native and _ancestor_window(native, _GA_ROOT) != window:
                    break
                password = _get(element, 35, wintypes.BOOL)  # get_CurrentIsPassword
                if password:
                    return None, True
                if password is not None:
                    text = _selected_text(element, rich=rich, mixed_value=self._mixed_value)
                    if text:
                        return text, False
                parent = _get(self._walker, 3, _PTR, (_PTR, element))  # GetParentElement
                _release(element)
                element = parent
        finally:
            _release(element)
        return None, False

    def _from_focus(self, window, point, *, rich):
        # Some providers return a non-text surface for a hit on their editor.
        element = _get(self._automation, 8, _PTR)  # GetFocusedElement
        if not element:
            return None
        try:
            process = wintypes.DWORD()
            _window_thread(window, ctypes.byref(process))
            if not process.value or _get(element, 20, ctypes.c_int) != process.value:
                return None
            bounds = _get(element, 43, wintypes.RECT)  # get_CurrentBoundingRectangle
            if not bounds or not (bounds.left <= point.x < bounds.right and bounds.top <= point.y < bounds.bottom):
                return None
            if _get(element, 35, wintypes.BOOL) != 0:  # get_CurrentIsPassword
                return None
            return _selected_text(element, rich=rich, mixed_value=self._mixed_value)
        finally:
            _release(element)

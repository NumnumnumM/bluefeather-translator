"""Protect saved API keys with the current Windows user's DPAPI credentials."""

import ctypes
from ctypes import wintypes


class _DataBlob(ctypes.Structure):
    _fields_ = [("size", wintypes.DWORD), ("data", ctypes.c_void_p)]


def _crypt(data: bytes, entropy: bytes, *, protect: bool) -> bytes:
    crypt32 = ctypes.WinDLL("crypt32", use_last_error=True)
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    function = crypt32.CryptProtectData if protect else crypt32.CryptUnprotectData
    blob_pointer = ctypes.POINTER(_DataBlob)
    function.argtypes = (
        blob_pointer, ctypes.c_void_p, blob_pointer, ctypes.c_void_p,
        ctypes.c_void_p, wintypes.DWORD, blob_pointer,
    )
    function.restype = wintypes.BOOL
    kernel32.LocalFree.argtypes = (ctypes.c_void_p,)
    kernel32.LocalFree.restype = ctypes.c_void_p

    buffer = ctypes.create_string_buffer(data, len(data))
    salt = ctypes.create_string_buffer(entropy, len(entropy))
    source = _DataBlob(len(data), ctypes.addressof(buffer))
    purpose = _DataBlob(len(entropy), ctypes.addressof(salt))
    result = _DataBlob()
    try:
        ui_forbidden = 0x1
        if not function(
            ctypes.byref(source), None, ctypes.byref(purpose), None, None, ui_forbidden, ctypes.byref(result),
        ):
            raise ctypes.WinError(ctypes.get_last_error())
        return ctypes.string_at(result.data, result.size)
    finally:
        ctypes.memset(buffer, 0, len(data))
        if result.data:
            ctypes.memset(result.data, 0, result.size)
            kernel32.LocalFree(result.data)


def protect(data: bytes, entropy: bytes) -> bytes:
    return _crypt(data, entropy, protect=True)


def unprotect(data: bytes, entropy: bytes) -> bytes:
    return _crypt(data, entropy, protect=False)

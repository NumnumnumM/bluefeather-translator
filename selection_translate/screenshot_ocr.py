"""Recognize a user-selected screen region locally and return text to Tk."""

from pathlib import Path
import queue
import re
import subprocess
import threading
import tkinter as tk

from screen_region import ScreenRegion, capture_bmp, crop_snapshot, cursor_position, snapshot_displays


_LANGUAGES = ("eng", "chi_sim")
_OCR_TIMEOUT_SECONDS = 30
_CHINESE_CHAR = r"[\u3400-\u4dbf\u4e00-\u9fff\uf900-\ufaff\U00020000-\U000323af，。！？；：、（）《》‘’“”【】]"
_OCR_CHINESE_SPACE = re.compile(rf"(?<={_CHINESE_CHAR})[ \t]+(?={_CHINESE_CHAR})")


class ScreenshotOcr:
    def __init__(self, root, directory, on_text, on_error, on_cancel=None, *, on_recognizing=None):
        self.root = root
        self.directory = Path(directory) / "ocr"
        self.on_text = on_text
        self.on_error = on_error
        self.on_cancel = on_cancel
        self.on_recognizing = on_recognizing
        self.region = ScreenRegion(root, self._selected, self._cancelled)
        self.active = False
        self._closed = threading.Event()
        self._lock = threading.Lock()
        self._process = None
        self._events = queue.SimpleQueue()
        self._timer = None
        self._snapshots = ()
        self.layout = "auto"

    def start(self):
        """Show the region selector. Return whether it was started."""
        if self.active or self._closed.is_set():
            return False
        position = (0, 0)
        try:
            position = cursor_position()
            if not (self.directory / "tesseract.exe").is_file() or not all(
                (self.directory / "tessdata" / f"{language}.traineddata").is_file()
                for language in _LANGUAGES
            ):
                raise OSError("截图识别组件缺失。请确认便携版的 ocr 文件夹完整。")
            self.active = True
            self._snapshots = snapshot_displays()
            self.region.show()
            return True
        except (OSError, tk.TclError) as error:
            self.region.close()
            self.active = False
            self._snapshots = ()
            message = str(error) if isinstance(error, OSError) else "无法打开截图选区。"
            self.on_error(message, position)
            return False

    def _selected(self, bounds, position):
        snapshots, self._snapshots = self._snapshots, ()
        if snapshots and self.on_recognizing:
            self.on_recognizing(position)
        # If a large desktop could not be snapshotted, wait for its overlays to clear.
        self._timer = self.root.after(0 if snapshots else 80, self._start_worker, bounds, position, snapshots)

    def _start_worker(self, bounds, position, snapshots):
        self._timer = None
        threading.Thread(target=self._recognize, args=(bounds, position, snapshots), name="Screenshot OCR", daemon=True).start()
        self._timer = self.root.after(40, self._poll)

    def _recognize(self, bounds, position, snapshots):
        try:
            image = crop_snapshot(snapshots, bounds) if snapshots else capture_bmp(bounds)
            if not snapshots and self.on_recognizing and not self._closed.is_set():
                self._events.put((None, None, position))
            del snapshots
            text = self._run_tesseract(image)
        except OSError as error:
            if not self._closed.is_set():
                self._events.put((self.on_error, str(error), position))
        else:
            if not self._closed.is_set():
                self._events.put((self.on_text, text, position))

    def _run_tesseract(self, image):
        command = [str(self.directory / "tesseract.exe"), "stdin", "stdout", "--tessdata-dir", "tessdata",
                   "-l", "+".join(_LANGUAGES), "--psm",
                   {"auto": "3", "block": "6", "sparse": "11"}.get(self.layout, "3"), "--dpi", "144"]
        with self._lock:
            if self._closed.is_set():
                return ""
            try:
                process = subprocess.Popen(
                    command, cwd=self.directory, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                    creationflags=subprocess.CREATE_NO_WINDOW,
                )
            except OSError as error:
                raise OSError("无法启动截图识别。请确认便携版的 ocr 文件夹完整。") from error
            self._process = process

        try:
            try:
                output, _ = process.communicate(image, timeout=_OCR_TIMEOUT_SECONDS)
            except subprocess.TimeoutExpired as error:
                process.kill()
                process.communicate()
                raise OSError("截图识别超时，请缩小框选范围后重试。") from error
            if process.returncode:
                raise OSError("截图识别失败。请缩小框选范围，或确认便携版的 ocr 文件夹完整。")
            text = output.decode("utf-8", errors="replace").replace("\r\n", "\n").strip()
            if not text:
                raise OSError("未识别到文字，请重新框选清晰的文字区域。")
            # Tesseract separates recognized Chinese words with ASCII spaces.
            return _OCR_CHINESE_SPACE.sub("", text)
        finally:
            with self._lock:
                self._process = None

    def _poll(self):
        self._timer = None
        while True:
            try:
                callback, value, position = self._events.get_nowait()
            except queue.Empty:
                self._timer = self.root.after(40, self._poll)
                return
            if callback is None:
                self.on_recognizing(position)
            else:
                self.active = False
                callback(value, position)
                return

    def _cancelled(self):
        self.active = False
        self._snapshots = ()
        if self.on_cancel:
            self.on_cancel()

    def close(self):
        self._closed.set()
        self.active = False
        self._snapshots = ()
        self.region.close()
        if self._timer is not None:
            self.root.after_cancel(self._timer)
            self._timer = None
        with self._lock:
            if self._process is not None and self._process.poll() is None:
                self._process.kill()

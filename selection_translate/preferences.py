"""Persist everyday choices independently of translation engine settings."""

import json
import os
from dataclasses import asdict, dataclass
from pathlib import Path
from tempfile import NamedTemporaryFile


@dataclass(frozen=True, slots=True)
class Preferences:
    target: str = "auto"
    popup_enabled: bool = True
    window_width: int = 880
    window_height: int = 490
    window_x: int | None = None
    window_y: int | None = None
    maximized: bool = False
    history_enabled: bool = True
    cache_enabled: bool = True
    idle_minutes: int = 10
    ocr_layout: str = "auto"


def _path(path):
    return Path(path) if path else (
        Path(os.getenv("LOCALAPPDATA") or Path.home() / "AppData" / "Local")
        / "HyMT-Translate" / "preferences.json"
    )


def load_preferences(path=None):
    try:
        data = json.loads(_path(path).read_text(encoding="utf-8"))
    except (OSError, ValueError, RecursionError):
        return Preferences()
    if not isinstance(data, dict):
        return Preferences()
    defaults = asdict(Preferences())
    for key in ("popup_enabled", "maximized", "history_enabled", "cache_enabled"):
        if type(data.get(key)) is bool:
            defaults[key] = data[key]
    if isinstance(data.get("target"), str):
        defaults["target"] = data["target"]
    for key, low, high in (
        ("window_width", 650, 10000), ("window_height", 360, 10000),
        ("window_x", -100000, 100000), ("window_y", -100000, 100000),
    ):
        value = data.get(key)
        if type(value) is int and low <= value <= high:
            defaults[key] = value
    if type(data.get("idle_minutes")) is int and data["idle_minutes"] in (0, 5, 10, 15, 30, 60):
        defaults["idle_minutes"] = data["idle_minutes"]
    if data.get("ocr_layout") in ("auto", "block", "sparse"):
        defaults["ocr_layout"] = data["ocr_layout"]
    return Preferences(**defaults)


def save_preferences(settings, path=None):
    destination = _path(path)
    destination.parent.mkdir(parents=True, exist_ok=True)
    temporary = None
    try:
        with NamedTemporaryFile(mode="w", encoding="utf-8", dir=destination.parent, delete=False) as stream:
            temporary = Path(stream.name)
            json.dump(asdict(settings), stream, ensure_ascii=False, indent=2)
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, destination)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)

"""Store the current user's translation appearance preferences."""

import json
import os
from dataclasses import asdict, dataclass
from pathlib import Path
from tempfile import NamedTemporaryFile


MIN_FONT_SIZE = 6
MAX_FONT_SIZE = 32
MIN_SPACING = 0
MAX_SPACING = 24
BUTTON_SIZES = {"small": 28, "medium": 36, "large": 44}
BUTTON_LABELS = {"small": "小", "medium": "中", "large": "大"}
DEFAULT_FONT_LABEL = "默认（随应用）"


@dataclass(frozen=True, slots=True)
class DisplaySettings:
    font_family: str = ""
    font_size: int = 12
    button_size: str = "medium"
    spacing: int = 6


def _settings_path(path: str | os.PathLike[str] | None) -> Path:
    if path is not None:
        return Path(path)
    local = os.getenv("LOCALAPPDATA")
    directory = Path(local) if local else Path.home() / "AppData" / "Local"
    return directory / "HyMT-Translate" / "display-settings.json"


def load_display_settings(path: str | os.PathLike[str] | None = None) -> DisplaySettings:
    """Read known settings, using defaults for missing or invalid values."""
    defaults = DisplaySettings()
    try:
        values = json.loads(_settings_path(path).read_text(encoding="utf-8"))
    except (OSError, ValueError, RecursionError):
        return defaults
    if not isinstance(values, dict):
        return defaults

    family = values.get("font_family")
    if not isinstance(family, str) or "\0" in family:
        family = defaults.font_family

    size = values.get("font_size")
    if type(size) is not int or not MIN_FONT_SIZE <= size <= MAX_FONT_SIZE:
        size = defaults.font_size

    button = values.get("button_size")
    if not isinstance(button, str) or button not in BUTTON_SIZES:
        button = defaults.button_size

    spacing = defaults.spacing
    for key in ("spacing", "paragraph_gap", "line_spacing"):
        value = values.get(key)
        if type(value) is int and MIN_SPACING <= value <= MAX_SPACING:
            spacing = value
            break

    return DisplaySettings(font_family=family.strip(), font_size=size, button_size=button, spacing=spacing)


def save_display_settings(settings: DisplaySettings, path: str | os.PathLike[str] | None = None) -> None:
    """Replace the settings file only after the new contents are safely written."""
    destination = _settings_path(path)
    destination.parent.mkdir(parents=True, exist_ok=True)
    temporary = None
    try:
        with NamedTemporaryFile(
            mode="w", encoding="utf-8", newline="\n", dir=destination.parent,
            prefix=f".{destination.stem}-", suffix=".tmp", delete=False,
        ) as stream:
            temporary = Path(stream.name)
            json.dump(asdict(settings), stream, ensure_ascii=False, indent=2)
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, destination)
    finally:
        if temporary is not None:
            try:
                temporary.unlink(missing_ok=True)
            except OSError:
                pass

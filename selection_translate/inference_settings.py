"""Persist the user's preference for local inference on this Windows account."""

import os
from pathlib import Path
from tempfile import NamedTemporaryFile


INFERENCE_DEVICES = {"auto": "自动（优先 GPU）", "cpu": "CPU"}


def _settings_path(path):
    if path is not None:
        return Path(path)
    local = os.getenv("LOCALAPPDATA")
    directory = Path(local) if local else Path.home() / "AppData" / "Local"
    return directory / "HyMT-Translate" / "inference-device.txt"


def load_inference_device(path=None):
    try:
        value = _settings_path(path).read_text(encoding="utf-8").strip()
    except (OSError, ValueError):
        return "auto"
    return value if value in INFERENCE_DEVICES else "auto"


def save_inference_device(device, path=None):
    if device not in INFERENCE_DEVICES:
        raise ValueError("无效的推理设备。")
    destination = _settings_path(path)
    destination.parent.mkdir(parents=True, exist_ok=True)
    temporary = None
    try:
        with NamedTemporaryFile(mode="w", encoding="utf-8", dir=destination.parent, delete=False) as stream:
            temporary = Path(stream.name)
            stream.write(device + "\n")
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, destination)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)

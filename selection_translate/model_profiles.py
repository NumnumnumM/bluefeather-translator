"""Named translation engines and prompts, with account-protected credentials."""

import json
import os
from dataclasses import dataclass, replace
from pathlib import Path
from tempfile import NamedTemporaryFile
from threading import RLock

from inference_settings import INFERENCE_DEVICES
from model_settings import ModelSettings, _read_cloud, _read_model_path, _serialize_cloud, validate_cloud_settings
from translation_prompt import validate_prompt_template


MAX_PROFILES = 50
MAX_PROFILE_NAME = 40
_MAX_FILE_BYTES = 4 * 1024 * 1024


@dataclass(frozen=True, slots=True)
class ModelProfile:
    name: str
    settings: ModelSettings
    inference_device: str = "auto"


def validate_profile_name(name):
    if not isinstance(name, str):
        raise ValueError("请输入配置名称。")
    name = name.strip()
    if not name or len(name) > MAX_PROFILE_NAME or any(ord(char) < 32 or ord(char) == 127 for char in name):
        raise ValueError(f"配置名称需为 1–{MAX_PROFILE_NAME} 个字符。")
    return name


def _profile_data(profile, directory):
    settings = profile.settings
    if settings.backend not in ("local", "cloud"):
        raise ValueError("请选择有效的模型来源。")
    if profile.inference_device not in INFERENCE_DEVICES:
        raise ValueError("请选择有效的推理设备。")
    model = settings.model_path
    if model is not None:
        model = Path(model)
        if not model.is_absolute() or model.suffix.casefold() != ".gguf" or "\0" in str(model):
            raise ValueError("请选择本地 GGUF 模型文件。")
        if directory is not None and model.is_relative_to(directory) and ".." not in model.parts:
            model = model.relative_to(directory)
    prompt = settings.prompt_template
    if prompt is not None:
        prompt = validate_prompt_template(prompt)
    return {
        "name": validate_profile_name(profile.name),
        "inference_device": profile.inference_device,
        "model_path": str(model) if model is not None else None,
        "prompt_template": prompt,
        "backend": settings.backend,
        # Preserve an unreadable key until the user replaces it in this profile.
        "cloud": _serialize_cloud(settings.cloud, active=False),
    }


def _read_profile(data, directory):
    if not isinstance(data, dict):
        raise ValueError("无法读取模型配置。")
    name = validate_profile_name(data.get("name"))
    prompt = data.get("prompt_template")
    if prompt is not None:
        prompt = validate_prompt_template(prompt)
    settings = ModelSettings(
        model_path=_read_model_path(data.get("model_path"), directory), prompt_template=prompt,
        backend="cloud" if data.get("backend") == "cloud" else "local", cloud=_read_cloud(data.get("cloud")),
    )
    device = data.get("inference_device", "auto")
    return ModelProfile(name, settings, device if device in INFERENCE_DEVICES else "auto")


class ModelProfilesStore:
    """Replace the complete profile collection before publishing any in-memory change."""

    def __init__(self, settings, inference_device="auto", *, directory=None, path=None):
        self.directory = Path(directory).absolute() if directory is not None else None
        local = Path(os.getenv("LOCALAPPDATA") or Path.home() / "AppData" / "Local")
        self.path = Path(path) if path is not None else local / "HyMT-Translate" / "model-profiles.json"
        self._lock = RLock()
        self._profiles = (ModelProfile("默认配置", settings, inference_device),)
        self.active_name = "默认配置"
        self._load()

    def _load(self):
        try:
            with self.path.open("rb") as stream:
                raw = stream.read(_MAX_FILE_BYTES + 1)
            if len(raw) > _MAX_FILE_BYTES:
                return
            data = json.loads(raw)
        except (OSError, ValueError, RecursionError):
            return
        if not isinstance(data, dict) or not isinstance(data.get("profiles"), list):
            return
        profiles = []
        names = set()
        for item in data["profiles"][:MAX_PROFILES]:
            try:
                profile = _read_profile(item, self.directory)
            except (TypeError, ValueError, OSError):
                continue
            folded = profile.name.casefold()
            if folded not in names:
                profiles.append(profile)
                names.add(folded)
        if profiles:
            self._profiles = tuple(profiles)
            self.active_name = next(
                (profile.name for profile in profiles if profile.name == data.get("active")), profiles[0].name,
            )

    def names(self):
        with self._lock:
            return tuple(profile.name for profile in self._profiles)

    def current(self):
        return self.get(self.active_name)

    def get(self, name):
        with self._lock:
            profile = next((profile for profile in self._profiles if profile.name == name), None)
            if profile is None:
                raise ValueError("此配置已不存在，请重新选择。")
            return profile

    def _write(self, profiles, active_name):
        data = {"version": 1, "active": active_name,
                "profiles": [_profile_data(profile, self.directory) for profile in profiles]}
        encoded = json.dumps(data, ensure_ascii=False, indent=2) + "\n"
        if len(encoded.encode("utf-8")) > _MAX_FILE_BYTES:
            raise ValueError("保存的模型配置过大，请缩短提示词或减少配置。")
        self.path.parent.mkdir(parents=True, exist_ok=True)
        temporary = None
        try:
            with NamedTemporaryFile(mode="w", encoding="utf-8", dir=self.path.parent,
                                    prefix=".model-profiles-", suffix=".tmp", delete=False) as stream:
                temporary = Path(stream.name)
                stream.write(encoded)
                stream.flush()
                os.fsync(stream.fileno())
            os.replace(temporary, self.path)
        finally:
            if temporary is not None:
                temporary.unlink(missing_ok=True)
        self._profiles = tuple(profiles)
        self.active_name = active_name

    def commit(self, settings, inference_device, *, name=None):
        with self._lock:
            name = validate_profile_name(name if name is not None else self.active_name)
            if settings.backend == "cloud" and not settings.cloud.credential_unavailable:
                settings = replace(settings, cloud=validate_cloud_settings(settings.cloud))
            if any(profile.name != name and profile.name.casefold() == name.casefold() for profile in self._profiles):
                raise ValueError("已有同名配置，请使用其他名称。")
            profile = ModelProfile(name, settings, inference_device)
            profiles = [profile if previous.name == name else previous for previous in self._profiles]
            if name not in self.names():
                if len(profiles) >= MAX_PROFILES:
                    raise ValueError(f"最多保存 {MAX_PROFILES} 套模型配置。")
                profiles.append(profile)
            self._write(profiles, name)
            return profile

    def rename(self, new_name):
        with self._lock:
            new_name = validate_profile_name(new_name)
            if new_name == self.active_name:
                return
            if any(profile.name.casefold() == new_name.casefold() for profile in self._profiles):
                raise ValueError("已有同名配置，请使用其他名称。")
            current = self.current()
            profiles = [replace(profile, name=new_name) if profile is current else profile for profile in self._profiles]
            self._write(profiles, new_name)

    def delete(self, name):
        with self._lock:
            self.get(name)
            if name == self.active_name:
                raise ValueError("请先切换到其他配置，再删除此配置。")
            profiles = [profile for profile in self._profiles if profile.name != name]
            self._write(profiles, self.active_name)

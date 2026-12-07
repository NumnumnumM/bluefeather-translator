"""Persist model selection, provider credentials, and the translation prompt."""

import base64
import ipaddress
import json
import os
import re
from dataclasses import dataclass, field
from pathlib import Path
from tempfile import NamedTemporaryFile
from urllib.parse import quote, urlsplit, urlunsplit

from translation_prompt import validate_prompt_template
from windows_credentials import protect, unprotect


_CHAT_PATH = "/chat/completions"
_DNS_LABEL = re.compile(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?")
_AUTHORITY = re.compile(r"(?:\[[^\[\]]+\]|[^:\[\]]+)(?::[0-9]+)?")
_API_KEY = re.compile(r"[!-~]{0,4096}")
_MAX_PROTECTED_KEY = 64 * 1024


@dataclass(frozen=True, slots=True)
class CloudSettings:
    base_url: str = ""
    model: str = ""
    api_key: str = field(default="", repr=False)
    credential_unavailable: bool = False
    _protected_key: str = field(default="", repr=False, compare=False)


@dataclass(frozen=True, slots=True)
class ModelSettings:
    model_path: Path | None = None
    prompt_template: str | None = None
    backend: str = "local"
    cloud: CloudSettings = CloudSettings()


def _base_url(value):
    invalid = "请输入有效的 API 地址，例如 https://example.com/v1。"
    if not isinstance(value, str):
        raise ValueError(invalid)
    value = value.strip(" ")
    if (len(value) > 2048 or any(char.isspace() or ord(char) < 32 or ord(char) == 127 for char in value)
            or any(char in value for char in "?#\\")):
        raise ValueError(invalid)
    try:
        parts = urlsplit(value)
        host = parts.hostname
        port = parts.port
        if (not host or not _AUTHORITY.fullmatch(parts.netloc) or parts.username is not None
                or parts.password is not None or "%" in host):
            raise ValueError
        try:
            address = ipaddress.ip_address(host)
        except ValueError:
            address = None
            if parts.netloc.startswith("["):
                raise ValueError from None
            host = host.encode("idna").decode("ascii").lower()
            labels = host.removesuffix(".").split(".")
            if len(host) > 254 or not all(_DNS_LABEL.fullmatch(label) for label in labels):
                raise ValueError
    except (ValueError, UnicodeError):
        raise ValueError(invalid) from None
    if parts.scheme != "https" and not (parts.scheme == "http" and address and address.is_loopback):
        raise ValueError("云端 API 地址必须使用 HTTPS。HTTP 仅允许本机回环 IP。")
    if port == 0:
        raise ValueError(invalid)
    authority = f"[{address}]" if isinstance(address, ipaddress.IPv6Address) else host
    default_port = 443 if parts.scheme == "https" else 80
    if port is not None and port != default_port:
        authority += f":{port}"
    path = quote(parts.path.rstrip("/"), safe="/%:@!$&'()*+,;=-._~") or "/v1"
    url = urlunsplit((parts.scheme, authority, path, "", ""))
    if len(url) > 2048:
        raise ValueError(invalid)
    return url


def cloud_completion_url(base_url):
    """Return the Chat Completions URL for a base URL or complete endpoint."""
    url = _base_url(base_url)
    return url if urlsplit(url).path.endswith(_CHAT_PATH) else url + _CHAT_PATH


def cloud_provider_origin(base_url):
    """Return the normalized scheme, host, and port for credential ownership."""
    parts = urlsplit(_base_url(base_url))
    return f"{parts.scheme}://{parts.netloc}"


def _model_name(value):
    if not isinstance(value, str) or len(value) > 512 or any(ord(char) < 32 or ord(char) == 127 for char in value):
        raise ValueError("请输入有效的云端模型名称。")
    return value.strip()


def _api_key(value):
    if not isinstance(value, str) or _API_KEY.fullmatch(value.strip(" ")) is None:
        raise ValueError("API 密钥包含无效字符。请重新复制服务商提供的密钥。")
    return value.strip(" ")


def validate_cloud_settings(cloud):
    """Validate the selected provider and return normalized settings."""
    base_url = _base_url(cloud.base_url)
    model = _model_name(cloud.model)
    if not model:
        raise ValueError("请输入服务商提供的模型名称。")
    if cloud.credential_unavailable:
        raise ValueError("无法读取已保存的 API 密钥，请重新填写。")
    return CloudSettings(base_url, model, _api_key(cloud.api_key))


def _credential_entropy(base_url):
    return f"HyMT-Translate/ChatCompletions/{cloud_provider_origin(base_url)}".encode("ascii")


def _read_cloud(data):
    if not isinstance(data, dict):
        return CloudSettings()
    try:
        base_url = _base_url(data.get("base_url"))
    except ValueError:
        base_url = ""
    try:
        model = _model_name(data.get("model"))
    except ValueError:
        model = ""
    encrypted = data.get("api_key_dpapi")
    if not encrypted:
        return CloudSettings(base_url, model)
    if not isinstance(encrypted, str) or len(encrypted) > _MAX_PROTECTED_KEY:
        return CloudSettings(base_url, model, credential_unavailable=True)
    try:
        if not base_url:
            raise ValueError
        plaintext = unprotect(base64.b64decode(encrypted, validate=True), _credential_entropy(base_url))
        api_key = _api_key(plaintext.decode("ascii"))
        if not api_key:
            raise ValueError
    except (OSError, ValueError):
        return CloudSettings(base_url, model, credential_unavailable=True, _protected_key=encrypted)
    return CloudSettings(base_url, model, api_key)


def _serialize_cloud(cloud, *, active):
    if active:
        cloud = validate_cloud_settings(cloud)
    base_url = _base_url(cloud.base_url) if cloud.base_url else ""
    model = _model_name(cloud.model)
    api_key = _api_key(cloud.api_key)
    data = {"base_url": base_url, "model": model}
    if api_key:
        if not base_url:
            raise ValueError("请填写 API 地址后再保存密钥。")
        try:
            encrypted = protect(api_key.encode("ascii"), _credential_entropy(base_url))
        except OSError:
            raise OSError("Windows 无法加密 API 密钥。") from None
        data["api_key_dpapi"] = base64.b64encode(encrypted).decode("ascii")
    elif cloud.credential_unavailable and cloud._protected_key:
        data["api_key_dpapi"] = cloud._protected_key
    return data


def _settings_path(path):
    if path is not None:
        return Path(path)
    local = os.getenv("LOCALAPPDATA")
    directory = Path(local) if local else Path.home() / "AppData" / "Local"
    return directory / "HyMT-Translate" / "model-settings.json"


def _read_model_path(value, directory):
    if not isinstance(value, str) or not value or "\0" in value:
        return None
    model = Path(value)
    if model.suffix.casefold() != ".gguf":
        return None
    if model.is_absolute():
        return model
    if directory is None or model.drive or model.root or ".." in model.parts:
        return None
    return Path(directory).absolute() / model


def load_model_settings(path=None, *, directory=None):
    try:
        data = json.loads(_settings_path(path).read_text(encoding="utf-8"))
    except (OSError, ValueError, RecursionError):
        return ModelSettings()
    if not isinstance(data, dict):
        return ModelSettings()

    model = _read_model_path(data.get("model_path"), directory)
    prompt = data.get("prompt_template")
    if isinstance(prompt, str):
        try:
            prompt = validate_prompt_template(prompt)
        except ValueError:
            prompt = None
    else:
        prompt = None
    backend = "cloud" if data.get("backend") == "cloud" else "local"
    return ModelSettings(model, prompt, backend, _read_cloud(data.get("cloud")))


def save_model_settings(settings, path=None, *, directory=None):
    if settings.backend not in ("local", "cloud"):
        raise ValueError("请选择有效的模型来源。")
    model = settings.model_path
    if model is not None:
        model = Path(model)
        if not model.is_absolute() or model.suffix.casefold() != ".gguf" or "\0" in str(model):
            raise ValueError("请选择本地 GGUF 模型文件。")
        if directory is not None and model.is_relative_to(Path(directory).absolute()) and ".." not in model.parts:
            model = model.relative_to(Path(directory).absolute())
    prompt = settings.prompt_template
    if prompt is not None:
        prompt = validate_prompt_template(prompt)

    data = {
        "model_path": str(model) if model is not None else None,
        "prompt_template": prompt,
        "backend": settings.backend,
        "cloud": _serialize_cloud(settings.cloud, active=settings.backend == "cloud"),
    }
    destination = _settings_path(path)
    destination.parent.mkdir(parents=True, exist_ok=True)
    temporary = None
    try:
        with NamedTemporaryFile(mode="w", encoding="utf-8", dir=destination.parent, delete=False) as stream:
            temporary = Path(stream.name)
            json.dump(data, stream, ensure_ascii=False, indent=2)
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, destination)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)

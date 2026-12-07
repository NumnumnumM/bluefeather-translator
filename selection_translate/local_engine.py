"""Manage the bundled llama.cpp server for the lifetime of the desktop app."""

import atexit
import ctypes
import http.client
import json
import os
import re
import secrets
import socket
import subprocess
import sys
import threading
import time
from dataclasses import dataclass
from pathlib import Path

from translation_backend import LlamaCppBackend, TranslationCancelled, TranslationError


MODEL_FILE = "Hy-MT2-1.8B-Q4_K_M.gguf"
_VULKAN_DEVICE = re.compile(rb"(?m)^[ \t]*(Vulkan[0-9]+)[ \t]*:")
_VULKAN_MODEL_BUFFER = re.compile(rb"\bVulkan[0-9]+ model buffer size\s*=\s*([0-9.]+) MiB")
_MAX_SERVER_PROPERTIES_BYTES = 2 * 1024 * 1024


@dataclass(frozen=True)
class _ModelService:
    client: LlamaCppBackend
    port: int
    api_key: str
    model: Path
    backend: str
    preference: str
    fallback_reason: str | None
    process: subprocess.Popen


def app_directory():
    if getattr(sys, "frozen", False):
        return Path(sys.executable).resolve().parent
    source = Path(__file__).resolve().parent
    return source.parent if source.name == "source" else source


class LocalEngine:
    def __init__(self, directory):
        self.directory = Path(directory).resolve()
        self._lock = threading.Lock()
        self._configuration_lock = threading.Lock()
        self._operation_lock = threading.Lock()
        self._closed = threading.Event()
        self._process = None
        self._service = None
        self._bundled_model = self.directory / "model" / MODEL_FILE
        self._model = self._bundled_model
        self._preference = "auto"
        atexit.register(self.close)

    def set_preference(self, mode):
        """Apply the chosen backend on the next translation or model load."""
        if mode not in ("auto", "cpu"):
            raise ValueError("未知的推理设备设置。")
        with self._configuration_lock:
            self._preference = mode

    def set_model(self, path: Path | None):
        """Select a local model for the next load, or select the bundled model with None."""
        model = self._bundled_model if path is None else Path(os.path.abspath(path))
        with self._configuration_lock:
            self._model = model

    def _configuration(self):
        with self._configuration_lock:
            return self._model, self._preference

    def _live_service(self):
        service = self._service
        if (not self._closed.is_set() and service is not None and service.process is self._process
                and service.process.poll() is None):
            return service
        return None

    def active_model(self) -> Path | None:
        """Return the path confirmed by the authenticated local server."""
        service = self._live_service()
        return service.model if service is not None else None

    def active_backend(self):
        service = self._live_service()
        return service.backend if service is not None else None

    @property
    def fallback_reason(self):
        service = self._live_service()
        return service.fallback_reason if service is not None else None

    def needs_load(self):
        """Check process liveness and whether the configured model/device is loaded."""
        service = self._live_service()
        return service is None or (service.model, service.preference) != self._configuration()

    @staticmethod
    def _server_ready(port, api_key, model):
        # Unlike /health, /props authenticates the request and identifies the model.
        connection = http.client.HTTPConnection("127.0.0.1", port, timeout=0.5)
        try:
            connection.request("GET", "/props", headers={"Authorization": f"Bearer {api_key}"})
            response = connection.getresponse()
            if response.status != 200:
                return False
            body = response.read(_MAX_SERVER_PROPERTIES_BYTES + 1)
            if len(body) > _MAX_SERVER_PROPERTIES_BYTES:
                return False
            properties = json.loads(body)
        except (OSError, http.client.HTTPException, ValueError):
            return False
        finally:
            connection.close()

        if not isinstance(properties, dict) or properties.get("is_sleeping"):
            return False
        path = properties.get("model_path")
        return isinstance(path, str) and os.path.normcase(path) == os.path.normcase(str(model))

    def _launch(self, runtime, args, *, api_key=None, capture=False):
        # Avoid inheriting llama.cpp settings or PyInstaller's DLL search directory.
        environment = {key: value for key, value in os.environ.items()
                       if not key.upper().startswith("LLAMA_")}
        if api_key:
            environment["LLAMA_API_KEY"] = api_key
        with self._lock:
            if self._closed.is_set():
                raise TranslationError("应用正在关闭。")
            if getattr(sys, "frozen", False):
                ctypes.windll.kernel32.SetDllDirectoryW(None)
            try:
                process = subprocess.Popen(
                    [str(runtime), *args],
                    cwd=runtime.parent,
                    env=environment,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE if capture else subprocess.DEVNULL,
                    stderr=subprocess.STDOUT if capture else subprocess.DEVNULL,
                    creationflags=subprocess.CREATE_NO_WINDOW,
                )
            except OSError as error:
                raise TranslationError(f"无法启动本地推理组件。{error}") from error
            self._process = process
            return process

    def _probe_vulkan(self, runtime):
        if not runtime.is_file() or not runtime.with_name("ggml-vulkan.dll").is_file():
            raise TranslationError("缺少 Vulkan 推理组件。")
        process = self._launch(runtime, ("--list-devices",), capture=True)
        try:
            output, _ = process.communicate(timeout=5)
        except subprocess.TimeoutExpired as error:
            raise TranslationError("Vulkan 设备检测超时。") from error
        except OSError as error:
            raise TranslationError("无法读取 Vulkan 设备检测结果。") from error
        finally:
            if not self._stop_process():
                raise TranslationError("无法停止 Vulkan 设备检测进程。")
        device = _VULKAN_DEVICE.search(output)
        if process.returncode != 0 or device is None:
            raise TranslationError("未检测到可用的 Vulkan GPU。")
        return device[1].decode("ascii")

    @staticmethod
    def _observe_offload(pipe, confirmed):
        # Drain diagnostics without storing them or logging translated content.
        with pipe:
            for line in pipe:
                if not confirmed.is_set():
                    # llama.cpp also prints an empty buffer during its memory estimate.
                    match = _VULKAN_MODEL_BUFFER.search(line)
                    if match and float(match[1]) > 0:
                        confirmed.set()

    @staticmethod
    def _validate_model(model):
        if model.suffix.casefold() != ".gguf":
            raise TranslationError(f"请选择 GGUF 模型文件（{model.name}）。")
        try:
            with model.open("rb") as stream:
                if stream.read(4) != b"GGUF":
                    raise TranslationError(f"文件不是有效的 GGUF 模型（{model.name}）。")
                return os.fstat(stream.fileno()).st_size
        except FileNotFoundError as error:
            raise TranslationError(f"找不到模型文件。\n{model}") from error
        except (OSError, ValueError) as error:
            raise TranslationError(f"无法读取模型文件。\n{model}") from error

    def _start(self, model, model_size, preference, *, backend="cpu", device=None, fallback_reason=None):
        runtime_folder = "runtime-vulkan" if backend == "vulkan" else "runtime"
        runtime = self.directory / runtime_folder / "llama-server.exe"
        if not runtime.is_file():
            raise TranslationError("缺少推理组件。请从完整的便携版文件夹启动。")

        try:
            with socket.socket() as reservation:
                reservation.bind(("127.0.0.1", 0))
                port = reservation.getsockname()[1]
        except OSError as error:
            raise TranslationError("无法分配本地模型端口，请重试。") from error
        base_url = f"http://127.0.0.1:{port}"
        api_key = secrets.token_urlsafe(24)
        threads = min(8, max(1, (os.cpu_count() or 2) // 2))
        args = [
            "--model", str(model), "--host", "127.0.0.1", "--port", str(port),
            "--threads", str(threads), "--ctx-size", "8192", "--parallel", "1", "--no-webui", "--offline",
        ]
        if device:
            args.extend(("--device", device, "--gpu-layers", "all", "--log-verbosity", "4"))
        else:
            args.extend(("--gpu-layers", "0", "--log-disable"))
        process = self._launch(runtime, args, api_key=api_key, capture=bool(device))
        confirmed = threading.Event()
        if device:
            threading.Thread(target=self._observe_offload, args=(process.stdout, confirmed), daemon=True).start()
        else:
            confirmed.set()

        load_timeout = max(20 if device else 45, model_size / (128 * 1024 * 1024))
        deadline = time.monotonic() + load_timeout
        offload_deadline = None
        while not self._closed.is_set() and time.monotonic() < deadline:
            if process.poll() is not None:
                raise TranslationError(f"模型启动失败（{model.name}，退出码 {process.returncode}）。请检查模型是否兼容。")
            if self._server_ready(port, api_key, model) and process.poll() is None:
                if confirmed.is_set():
                    client = LlamaCppBackend(base_url, api_key=api_key, bundled_hy_mt18=model == self._bundled_model)
                    return _ModelService(client, port, api_key, model, backend, preference, fallback_reason, process)
                if offload_deadline is None:
                    offload_deadline = time.monotonic() + 1
                if time.monotonic() >= offload_deadline:
                    raise TranslationError("未确认模型已加载到 Vulkan GPU。")
            self._closed.wait(0.15)

        self._stop_process()
        if self._closed.is_set():
            raise TranslationError("应用正在关闭。")
        raise TranslationError("本地模型启动超时。请重试，并确认模型和推理组件文件完整。")

    def is_ready(self):
        """Read cached readiness and process liveness without making an HTTP request."""
        return self._live_service() is not None

    def warm_up(self):
        """Load or verify the model on the translation worker."""
        with self._operation_lock:
            self._warm_up(*self._configuration())

    def reload(self):
        """Restart the configured local model on the translation worker."""
        with self._operation_lock:
            self._warm_up(*self._configuration(), force=True)

    def _warm_up(self, model, preference, *, force=False):
        if self._closed.is_set():
            raise TranslationError("应用正在关闭。")
        service = self._live_service()
        if (not force and service is not None and (service.model, service.preference) == (model, preference)
                and self._server_ready(service.port, service.api_key, service.model)):
            return service
        model_size = self._validate_model(model)
        self._service = None
        if not self._stop_process():
            raise TranslationError("无法停止无响应的模型进程，请稍后重试。")
        fallback_reason = None
        if preference == "auto":
            try:
                device = self._probe_vulkan(self.directory / "runtime-vulkan" / "llama-server.exe")
                self._service = self._start(model, model_size, preference, backend="vulkan", device=device)
                return self._service
            except TranslationError as error:
                if self._closed.is_set() or not self._stop_process():
                    raise
                fallback_reason = str(error)
        self._service = self._start(model, model_size, preference, fallback_reason=fallback_reason)
        return self._service

    def translate(self, text, target, *, prompt_template=None):
        return self._translate("translate", text, target, prompt_template=prompt_template)

    def translate_rich(self, content, target, *, prompt_template=None):
        return self._translate("translate_rich", content, target, prompt_template=prompt_template)

    def translate_incrementally(self, content, target, *, on_progress=None, cancelled=None, glossary=None,
                                prompt_template=None, on_partial=None, on_segment=None):
        callbacks = {}
        if on_partial is not None:
            callbacks["on_partial"] = on_partial
        if on_segment is not None:
            callbacks["on_segment"] = on_segment
        return self._translate(
            "translate_incrementally", content, target,
            on_progress=on_progress, cancelled=cancelled, glossary=glossary, prompt_template=prompt_template,
            **callbacks,
        )

    def _translate(self, operation, content, target, **options):
        with self._operation_lock:
            model, preference = self._configuration()
            service = self._live_service()
            if service is None or (service.model, service.preference) != (model, preference):
                service = self._warm_up(model, preference)
            return self._translate_using(service, operation, content, target, options)

    def _translate_using(self, service, operation, content, target, options):
        if options.get("prompt_template") is None:
            options.pop("prompt_template", None)
        partial = False

        def record_callback(callback):
            def record(*args):
                nonlocal partial
                partial = True
                callback(*args)

            return record

        if service.backend == "vulkan":
            for name in ("on_progress", "on_partial", "on_segment"):
                callback = options.get(name)
                if callback is not None:
                    options[name] = record_callback(callback)
        while True:
            try:
                return getattr(service.client, operation)(content, target, **options)
            except TranslationCancelled:
                raise
            except TranslationError as error:
                if self._live_service() is service and self._server_ready(service.port, service.api_key, service.model):
                    raise
                self._service = None
                if service.backend != "vulkan" or self._closed.is_set():
                    raise TranslationError("本地模型失去响应，请重新加载模型后重试。") from error
                cancelled = options.get("cancelled")
                if cancelled is not None and cancelled():
                    raise TranslationCancelled("已取消翻译。") from error
                if not self._stop_process():
                    raise TranslationError("无法停止无响应的 GPU 模型进程，请稍后重试。") from error
                model_size = self._validate_model(service.model)
                service = self._start(service.model, model_size, service.preference, fallback_reason="Vulkan 模型失去响应。")
                self._service = service
                if partial:
                    raise TranslationError("GPU 推理中断，已切换到 CPU。已翻译的段落已保留，请重新翻译。") from error

    def _stop_process(self):
        with self._lock:
            process = self._process
            if process is not None and process.poll() is None:
                try:
                    process.terminate()
                    process.wait(timeout=2)
                except (OSError, subprocess.TimeoutExpired):
                    if process.poll() is None:
                        return False
            self._process = None
            return True

    def unload(self):
        """Release model resources on the translation worker."""
        with self._operation_lock:
            self._service = None
            self._stop_process()

    def close(self):
        self._closed.set()
        self._stop_process()

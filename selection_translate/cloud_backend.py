"""Translate through a configurable OpenAI-compatible Chat Completions API."""

from functools import partial
import http.client
import json
import ssl
import time
from urllib.parse import urlsplit

from model_settings import CloudSettings, cloud_completion_url, validate_cloud_settings
from translation_backend import (
    MAX_RESPONSE_BYTES, TranslationBackend, TranslationError, _CancellableResponse,
    _PartialText, _TranslationContentError, _TranslationLimitError, _check_cancelled, _translation_text,
)


# Cumulative streams resend prior content in every event, so their transport
# can be much larger than the completed text. The decoded result stays bounded.
MAX_CUMULATIVE_STREAM_BYTES = 64 * MAX_RESPONSE_BYTES


class _StreamingUnavailable(TranslationError):
    pass


class CloudBackend(TranslationBackend):
    def __init__(self, base_url, model, api_key="", *, timeout=90):
        settings = validate_cloud_settings(CloudSettings(base_url=base_url, model=model, api_key=api_key))
        self._endpoint = urlsplit(cloud_completion_url(settings.base_url))
        self._model = settings.model
        model_family = self._model.rsplit("/", 1)[-1].casefold()
        self._cumulative_stream = model_family == "qwen-mt-plus" or model_family.startswith("qwen-mt-plus-")
        self._timeout = timeout
        self._headers = {"Content-Type": "application/json", "Accept": "application/json"}
        if settings.api_key:
            self._headers["Authorization"] = f"Bearer {settings.api_key}"

    def test_connection(self, cancelled=None):
        """Check the configured model using a short request with no selected text."""
        self._complete_instruction("Reply with OK.", temperature=0.0, cancelled=cancelled)

    def _complete_streamed_instruction(self, instruction, *, temperature, cancelled, on_partial):
        return self._complete_instruction(
            instruction, temperature=temperature, cancelled=cancelled, on_partial=on_partial,
        )

    def _complete_instruction(self, instruction, *, temperature, cancelled=None, on_partial=None):
        # Some compatible models reject sampling options. Use the provider defaults.
        payload = {
            "model": self._model,
            "messages": [{"role": "user", "content": instruction}],
            "stream": on_partial is not None,
        }
        try:
            response = self._post(json.dumps(payload).encode("ascii"), cancelled, on_partial=on_partial)
        except _StreamingUnavailable:
            # Some compatible endpoints accept only ordinary chat responses.
            # Retry only a rejected stream request, before any text was received.
            payload["stream"] = False
            response = self._post(json.dumps(payload).encode("ascii"), cancelled)
        choices = response.get("choices")
        if not isinstance(choices, list) or not choices or not isinstance(choices[0], dict):
            raise TranslationError("云端 API 返回了不兼容的响应。请检查 API 地址和模型名称。")
        choice = choices[0]
        finish = choice.get("finish_reason")
        if finish == "length":
            raise _TranslationLimitError("云端模型达到单次输出上限，请缩短原文后重试。")
        if finish == "content_filter":
            raise TranslationError("云端模型未返回译文，服务限制了本次请求。")
        message = choice.get("message")
        if not isinstance(message, dict) or message.get("refusal"):
            raise TranslationError("云端模型未返回可用的译文。")
        try:
            result = _translation_text(message.get("content"))
            result.encode("utf-8")
            return result
        except (_TranslationContentError, UnicodeEncodeError):
            raise _TranslationContentError("云端模型未返回可用的译文。") from None

    def _post(self, body, cancelled, *, on_partial=None):
        _check_cancelled(cancelled)
        endpoint = self._endpoint
        connect_timeout = min(self._timeout, 10)
        connection = None
        try:
            if endpoint.scheme == "https":
                connection = http.client.HTTPSConnection(
                    endpoint.hostname, endpoint.port, timeout=connect_timeout, context=ssl.create_default_context(),
                )
            else:
                connection = http.client.HTTPConnection(endpoint.hostname, endpoint.port, timeout=connect_timeout)
            connection.response_class = partial(
                _CancellableResponse, cancelled=cancelled, deadline=time.monotonic() + self._timeout,
            )
            connection.connect()
            _check_cancelled(cancelled)
            # Direct connections leave redirects and environment proxies out of credential handling.
            connection.request("POST", endpoint.path, body, self._headers)
            connection.sock.settimeout(self._timeout)
            with connection.getresponse() as response:
                _check_cancelled(cancelled)
                if on_partial is not None and response.status in (400, 422, 501):
                    raise _StreamingUnavailable("云端 API 未接受流式请求。")
                if response.status != 200:
                    raise TranslationError(_status_error(response.status))
                media_type = response.getheader("Content-Type", "").split(";")[0].strip().lower()
                if on_partial is not None and media_type == "text/event-stream":
                    return _read_chat_stream(
                        response, cancelled, on_partial, cumulative=self._cumulative_stream,
                    )
                raw = response.read(MAX_RESPONSE_BYTES + 1)
        except ssl.SSLCertVerificationError:
            _check_cancelled(cancelled)
            raise TranslationError("云端 API 的 HTTPS 证书校验失败，请检查服务地址和系统时间。") from None
        except TimeoutError:
            _check_cancelled(cancelled)
            raise TranslationError("云端 API 请求超时，请检查网络后重试。") from None
        except (OSError, http.client.HTTPException, ValueError):
            _check_cancelled(cancelled)
            raise TranslationError("无法连接到云端 API，请检查服务地址和网络。") from None
        finally:
            if connection is not None:
                connection.close()
        _check_cancelled(cancelled)
        if len(raw) > MAX_RESPONSE_BYTES:
            raise TranslationError("云端 API 响应过长，请缩短原文后重试。")
        try:
            data = json.loads(raw)
        except (ValueError, RecursionError):
            raise TranslationError("云端 API 返回了无法读取的响应。") from None
        if not isinstance(data, dict) or "error" in data:
            raise TranslationError("云端 API 未完成请求，请检查模型配置后重试。")
        return data


def _read_chat_stream(response, cancelled, on_partial, *, cumulative=False):
    parts = []
    emit = _PartialText(on_partial)
    remaining = MAX_CUMULATIVE_STREAM_BYTES if cumulative else MAX_RESPONSE_BYTES
    data_lines = []
    while line := response.readline(remaining + 1):
        _check_cancelled(cancelled)
        remaining -= len(line)
        if remaining < 0:
            raise TranslationError("云端 API 响应过长，请缩短原文后重试。")
        line = line.rstrip(b"\r\n")
        if line.startswith(b"data:"):
            data_lines.append(line[5:].lstrip(b" "))
        elif not line and data_lines:
            payload = b"\n".join(data_lines)
            data_lines.clear()
            if payload == b"[DONE]":
                # Providers must report a finish reason before closing. A bare
                # DONE could otherwise accept truncated output as a valid cache.
                break
            try:
                event = json.loads(payload)
            except (ValueError, RecursionError):
                raise TranslationError("云端 API 返回了无法读取的流式响应。") from None
            if not isinstance(event, dict) or "error" in event:
                raise TranslationError("云端 API 未完成请求，请稍后重试。")
            choices = event.get("choices")
            if not isinstance(choices, list):
                raise TranslationError("云端 API 返回了不兼容的流式响应。")
            if not choices:
                continue
            choice = choices[0]
            if not isinstance(choice, dict):
                raise TranslationError("云端 API 返回了不兼容的流式响应。")
            delta = choice.get("delta")
            if not isinstance(delta, dict) or delta.get("refusal"):
                raise TranslationError("云端模型未返回可用的译文。")
            token = delta.get("content")
            if token is not None:
                if not isinstance(token, str):
                    raise TranslationError("云端 API 返回了不兼容的流式内容。")
                try:
                    encoded = token.encode("utf-8")
                except UnicodeEncodeError:
                    raise TranslationError("云端 API 返回了无法读取的流式内容。") from None
                if len(encoded) > MAX_RESPONSE_BYTES:
                    raise TranslationError("云端 API 响应过长，请缩短原文后重试。")
                if cumulative:
                    if token:
                        parts[:] = [token]
                else:
                    parts.append(token)
                if token:
                    emit("".join(parts))
            finish = choice.get("finish_reason")
            if finish is not None:
                text = "".join(parts)
                emit(text, final=True)
                return {"choices": [{"message": {"content": text}, "finish_reason": finish}]}
    _check_cancelled(cancelled)
    raise TranslationError("云端 API 未完整返回译文，请重试。")


def _status_error(status):
    if status in (401, 403):
        return f"云端 API 验证失败（HTTP {status}），请检查密钥和模型权限。"
    if status == 402:
        return "云端 API 账户余额或额度不足（HTTP 402）。"
    if status == 404:
        return "云端 API 地址或模型不存在（HTTP 404），请检查配置。"
    if status == 429:
        return "云端 API 达到请求频率或用量限制（HTTP 429），请稍后重试。"
    if 500 <= status < 600:
        return f"云端 API 暂时不可用（HTTP {status}），请稍后重试。"
    return f"云端 API 请求失败（HTTP {status}），请检查配置。"

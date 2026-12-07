"""Preserve Qwen-MT cumulative streams and ordinary incremental chat streams."""

from contextlib import contextmanager
from dataclasses import asdict
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
from pathlib import Path
import sys
import threading
from tempfile import TemporaryDirectory
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().with_name("selection_translate")))
from cloud_backend import CloudBackend, _read_chat_stream
from rich_text import RichText
from history_store import HistoryStore, cache_key
from translation_backend import MAX_RESPONSE_BYTES, TranslationCancelled, TranslationError


def event(content=None, *, finish=None):
    delta = {} if content is None else {"content": content}
    data = {"choices": [{"delta": delta, "finish_reason": finish}]}
    return b"data: " + json.dumps(data, ensure_ascii=False).encode("utf-8") + b"\n\n"


def stream(values, *, finish_content=None):
    return b"".join(event(value) for value in values) + event(finish_content, finish="stop") + b"data: [DONE]\n\n"


def parsed(values, *, cumulative=False, finish_content=None):
    partials = []
    result = _read_chat_stream(
        io.BytesIO(stream(values, finish_content=finish_content)), None, partials.append,
        cumulative=cumulative,
    )
    return result["choices"][0]["message"]["content"], partials


def check_protocols():
    snapshots = ["最新", "最新消息", "最新消息：@", "最新消息：@InvoiceQsystem", "最新消息：@InvoiceQsystem，融资完成。"]
    expected = snapshots[-1]
    result, partials = parsed(snapshots, cumulative=True, finish_content=expected)
    assert result == expected
    assert partials[-1] == expected and all(value in snapshots for value in partials)

    # A cumulative provider can repeat a full snapshot or revise the prior prefix.
    result, partials = parsed(["这里", "这里显示", "这里展示内容", "这里展示内容"], cumulative=True)
    assert result == "这里展示内容" and partials[-1] == result
    result, _ = parsed(["翻译", "翻译翻译", "翻译翻译"], cumulative=True)
    assert result == "翻译翻译"
    result, _ = parsed(["完整译文"], cumulative=True, finish_content="")
    assert result == "完整译文"

    # Repeated words and prefix-like tokens are real content in an ordinary delta stream.
    result, _ = parsed(["哈", "哈", "！"])
    assert result == "哈哈！"
    result, _ = parsed(["哈", "哈哈"], finish_content="！")
    assert result == "哈哈哈！"
    result, _ = parsed(["译文", "译文"])
    assert result == "译文译文"

    cancelled = threading.Event()

    def stop_after_first(_value):
        cancelled.set()

    try:
        _read_chat_stream(io.BytesIO(stream(snapshots)), cancelled.is_set, stop_after_first, cumulative=True)
    except TranslationCancelled:
        pass
    else:
        raise AssertionError("A cumulative stream ignored cancellation")


def check_transport_and_result_limits():
    final = "长译文。" * 5000
    data = stream([final] * 30, finish_content=final)
    assert len(data) > MAX_RESPONSE_BYTES and len(final.encode("utf-8")) < MAX_RESPONSE_BYTES
    result = _read_chat_stream(io.BytesIO(data), None, lambda _value: None, cumulative=True)
    assert result["choices"][0]["message"]["content"] == final

    def expect_limit(data):
        try:
            _read_chat_stream(io.BytesIO(data), None, lambda _value: None, cumulative=True)
        except TranslationError as error:
            assert "响应过长" in str(error)
        else:
            raise AssertionError("A cumulative stream exceeded its limit")

    expect_limit(stream(["x" * (MAX_RESPONSE_BYTES + 1)]))
    with patch("cloud_backend.MAX_CUMULATIVE_STREAM_BYTES", 200):
        expect_limit(stream(["短译文"] * 5))


@contextmanager
def server():
    requests = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requests.append(request)
            assert request["stream"] is True
            model = request["model"]
            instruction = request["messages"][0]["content"]
            if model.rsplit("/", 1)[-1].casefold().startswith("qwen-mt-plus"):
                if "First paragraph" in instruction:
                    frames = ["最", "最新", "最新消息。"]
                elif "Second paragraph" in instruction:
                    frames = ["该公司", "该公司目前", "该公司目前提供服务。"]
                else:
                    frames = ["监管", "监管安排", "监管安排已经更新。"]
                body = stream(frames, finish_content=frames[-1])
            else:
                body = stream(["哈", "哈哈"], finish_content="！")
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as httpd:
        thread = threading.Thread(target=httpd.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{httpd.server_port}/v1", requests
        finally:
            httpd.shutdown()
            thread.join()


def check_model_detection_and_segments():
    with server() as (address, requests):
        client = CloudBackend(address, "qwen-mt-plus")
        partials, segments = [], []
        result = client.translate_incrementally(
            "First paragraph.\n\nSecond paragraph.\n\nThird paragraph.", "zh",
            on_partial=partials.append,
            on_segment=lambda source, translated: segments.append((source, translated)),
        )
        expected = "最新消息。\n\n该公司目前提供服务。\n\n监管安排已经更新。"
        assert result == RichText(expected), result
        assert partials[-1] == result
        assert [piece.text for _, piece in segments] == ["最新消息。", "该公司目前提供服务。", "监管安排已经更新。"]
        assert len(requests) == 3

        for model in ("qwen-mt-plus-latest", "provider/qwen-mt-plus"):
            client = CloudBackend(address, model)
            result = client.translate_incrementally("First paragraph.", "zh", on_partial=lambda _piece: None)
            assert result.text == "最新消息。", (model, result)

        # General Qwen chat models continue using incremental chunks.
        client = CloudBackend(address, "qwen-plus")
        result = client.translate_incrementally("Token repeats", "zh", on_partial=lambda _piece: None)
        assert result.text == "哈哈哈！", result


def check_legacy_cache():
    source = RichText("Original")
    identity = ("cloud", "https://example.com/v1", "qwen-mt-plus")
    legacy = {
        "version": 1, "source": asdict(source), "target": "zh", "model": identity,
        "prompt": None, "glossary": None,
    }
    legacy_json = json.dumps(legacy, sort_keys=True, ensure_ascii=False, separators=(",", ":"))
    legacy_key = hashlib.sha256(legacy_json.encode("utf-8")).hexdigest()
    current_key = cache_key(source, "zh", identity, None, None)
    with TemporaryDirectory() as directory:
        store = HistoryStore(Path(directory) / "history.sqlite3")
        store.cache_put(legacy_key, RichText("旧旧译文"))
        assert store.cache_get(current_key) is None
        store.cache_put(current_key, RichText("正常译文"))
        assert store.cache_get(current_key).text == "正常译文"
        assert store.cache_get(legacy_key).text == "旧旧译文"


if __name__ == "__main__":
    check_protocols()
    check_transport_and_result_limits()
    check_model_detection_and_segments()
    check_legacy_cache()
    print("Cumulative Qwen-MT snapshots, finish frames, segment joins, cancellation and repeated delta words passed.")

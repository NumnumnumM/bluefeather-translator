"""Check visible SSE updates, validated formatting, and split replacement."""

from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import sys
import threading

sys.path.insert(0, str(Path(__file__).resolve().parent / "selection_translate"))

from cloud_backend import CloudBackend
from glossary import Glossary
from rich_text import RichText, StyleSpan
from translation_backend import LlamaCppBackend, TranslationBackend, _PartialText, _TranslationLimitError


@contextmanager
def server(*, cloud):
    visible = threading.Event()
    requested = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requested.append(request)
            if self.path == "/tokenize":
                self.json_response({"tokens": [11, 12]})
                return
            instruction = request["messages"][0]["content"] if cloud else ""
            if "No stream" in instruction:
                if request["stream"]:
                    self.send_response(400)
                    self.end_headers()
                else:
                    self.json_response({"choices": [{"message": {"content": "你好"}, "finish_reason": "stop"}]})
                return
            if "<mtf1>" in instruction:
                assert request["stream"] is False
                self.json_response({"choices": [{"message": {"content": "<mtf1>你好</mtf1>世界"},
                                                  "finish_reason": "stop"}]})
                return
            if "⟦HMTL1⟧" in instruction:
                assert request["stream"] is False
                self.json_response({"choices": [{"message": {"content": "你好 ⟦HMTL1⟧"},
                                                  "finish_reason": "stop"}]})
                return
            assert request["stream"] is True
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            if cloud:
                self.event({"choices": [{"delta": {"role": "assistant"}, "finish_reason": None}]})
                self.event({"choices": [{"delta": {"content": "你"}, "finish_reason": None}]})
            else:
                self.event({"content": "你", "stop": False})
            # The callback must run before any completion can be sent.
            assert visible.wait(2), "The first token was buffered until completion."
            if cloud:
                self.event({"choices": [{"delta": {"content": "好"}, "finish_reason": None}]})
                self.event({"choices": [{"delta": {}, "finish_reason": "stop"}]})
            else:
                self.event({"content": "好", "stop": False})
                self.event({"content": "", "stop": True})

        def event(self, event):
            self.wfile.write(b"data: " + json.dumps(event).encode("ascii") + b"\n\n")
            self.wfile.flush()

        def json_response(self, response):
            data = json.dumps(response).encode("ascii")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as httpd:
        thread = threading.Thread(target=httpd.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{httpd.server_port}", visible, requested
        finally:
            httpd.shutdown()
            thread.join()


def check_transport(cloud):
    with server(cloud=cloud) as (address, visible, _requests):
        client = CloudBackend(address, "fixture-model") if cloud else LlamaCppBackend(address, bundled_hy_mt18=True)
        partials, segments = [], []

        def receive(value):
            partials.append(value)
            visible.set()

        result = client.translate_incrementally(
            "# Hello\n\nHello", "zh", on_partial=receive,
            on_segment=lambda source, target: segments.append((source, target)),
        )
        assert result == RichText("# 你好\n\n你好"), result
        assert partials[0].text == "# 你", partials
        assert partials[-1] == result, partials
        assert segments == [(RichText("Hello"), RichText("你好"))] * 2
        if cloud:
            partials.clear()
            rich = RichText("Hello world", (StyleSpan(0, 5, frozenset({"bold"})),))
            result = client.translate_incrementally(rich, "zh", on_partial=receive)
            assert not partials and result.text == "你好世界" and result.spans
            result = client.translate_incrementally("Hello `code`", "zh", glossary=Glossary(), on_partial=receive)
            assert not partials and "`code`" in result.text and "HMTL" not in result.text
            result = client.translate_incrementally("No stream", "zh", on_partial=receive)
            assert result.text == "你好" and not partials
            assert [_requests[-2]["stream"], _requests[-1]["stream"]] == [True, False]


def check_splitting():
    class SplittingBackend(TranslationBackend):
        def translate_rich(self, content, target, *, on_partial=None, **_options):
            if len(content.text) > 7:
                on_partial(RichText("discarded"))
                raise _TranslationLimitError("Split fixture")
            output = RichText(content.text.upper())
            on_partial(output)
            return output

    partials, segments = [], []
    result = SplittingBackend().translate_incrementally(
        "# one two three", "en", on_partial=partials.append,
        on_segment=lambda source, target: segments.append((source, target)),
    )
    assert result.text == "# ONE TWO THREE", result
    assert partials[0].text == "# discarded" and partials[1] == RichText("")
    assert partials[-1] == result
    assert len(segments) >= 2 and all("discarded" not in target.text for _, target in segments)
    assert " ".join(target.text for _, target in segments) == "ONE TWO THREE"


def check_response_wrappers():
    partials = []
    emit = _PartialText(partials.append)
    for token in ("<", "<think>", "<think>hidden reasoning", "<think>hidden reasoning</think><ans"):
        emit(token, final=True)
    assert not partials
    emit("<think>hidden reasoning</think><answer>visible", final=True)
    emit("<think>hidden reasoning</think><answer>visible</ans", final=True)
    emit("<think>hidden reasoning</think><answer>visible</answer>", final=True)
    assert partials == ["visible"], partials


if __name__ == "__main__":
    check_transport(cloud=True)
    check_transport(cloud=False)
    check_splitting()
    check_response_wrappers()
    print("Cloud/local SSE updates arrive before completion, formatting stays validated, and splits replace partials.")

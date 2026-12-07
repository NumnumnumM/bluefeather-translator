"""Verify history retention, rich cache isolation, concurrency, and exports."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from dataclasses import replace
import json
from pathlib import Path
import sqlite3
import sys
from tempfile import TemporaryDirectory
from unittest.mock import patch

work = Path(__file__).resolve().parent
sys.path.insert(0, str(work / "selection_translate"))

from glossary import Glossary, GlossaryEntry
from history_dialog import _write_export
import history_store
from history_store import HistoryStore, cache_key
from rich_text import RichText, StyleSpan


with TemporaryDirectory(dir=work) as directory:
    path = Path(directory) / "history.sqlite3"
    store = HistoryStore(path)
    source = RichText("bold original", (StyleSpan(0, 4, frozenset({"bold"})),))
    result = RichText("加粗译文", (StyleSpan(0, 2, frozenset({"bold", "underline"})),))
    glossary = Glossary((GlossaryEntry("original", "原文", "zh"),))
    identity = {"backend": "local", "model": "test.gguf", "size": 10, "modified": 20}
    base = (source, "zh", identity, None, glossary)
    key = cache_key(*base)
    assert key == cache_key(*base)
    alternatives = (
        (RichText(source.text), "zh", identity, None, glossary),
        (source, "en", identity, None, glossary),
        (source, "zh", {**identity, "modified": 21}, None, glossary),
        (source, "zh", {"backend": "cloud", "model": "same", "endpoint": "https://one.test"}, None, glossary),
        (source, "zh", identity, "Translate {text} to {target_language}.", glossary),
        (source, "zh", identity, None, replace(glossary, protect_literals=False)),
    )
    assert all(cache_key(*value) != key for value in alternatives)
    assert len({key, *(cache_key(*value) for value in alternatives)}) == len(alternatives) + 1

    segments = ((source.slice(0, 4), result.slice(0, 2)), (source.slice(4, 13), result.slice(2, 4)))
    identifier = store.record(source, result, "zh", "Test model", segments=segments)
    record = store.get(identifier)
    assert record.source == source and record.result == result and not record.favourite
    assert record.segments == segments
    store.set_favourite(identifier, True)
    assert store.search(favourites=True)[0].favourite
    assert len(store.search("original")) == len(store.search("译文")) == 1
    store.record("100%_literal", "test", "en", "Test")
    assert len(store.search("%_")) == 1 and not store.search("%nonexistent")
    store.cache_put(key, result, segments=segments)
    assert store.cache_get(key) == result
    assert store.cache_segments(key) == segments
    assert HistoryStore(path).get(identifier).source == source
    assert HistoryStore(path).cache_get(key) == result
    assert HistoryStore(path).cache_segments(key) == segments

    with patch.object(history_store, "MAX_HISTORY", 5), patch.object(history_store, "MAX_CACHE", 3):
        for index in range(10):
            store.record(f"source {index}", f"result {index}", "zh", "Test")
        assert len(store.search(limit=100)) == 5 and store.get(identifier).favourite
        for index in range(5):
            store.cache_put(f"cache-{index}", f"text {index}")
        assert store.cache_get("cache-0") is None and store.cache_get("cache-4").text == "text 4"
        assert store.cache_get("cache-2").text == "text 2"
        store.cache_put("newest", "newest")
        assert store.cache_get("cache-3") is None
        for row in store.search():
            store.set_favourite(row.id, True)
        assert store.record("no room", "new result", "en", "Test") is None
        assert len(store.search()) == 5

    store.clear()
    def write(index):
        return store.record(f"parallel {index}", result, "zh", "Thread")
    with ThreadPoolExecutor(max_workers=6) as workers:
        identifiers = list(workers.map(write, range(36)))
    assert len(set(identifiers)) == len(store.search()) == 36
    store.set_favourite(identifiers[0], True)
    exported = Path(directory) / "export.json"
    _write_export(exported, store.search())
    values = json.loads(exported.read_text(encoding="utf-8"))
    assert values[0]["result"]["spans"][0]["styles"] == ["bold", "underline"]
    csv_path = Path(directory) / "export.csv"
    _write_export(csv_path, store.search())
    assert "原文" in csv_path.read_text(encoding="utf-8-sig")

    with closing(sqlite3.connect(path)) as database, database:
        database.execute("UPDATE cache SET result_spans = 'invalid' WHERE key = 'cache-4'")
    assert store.cache_get("cache-4") is None
    store.clear_cache()
    assert store.cache_get("newest") is None
    store.delete(identifiers[0])
    assert store.get(identifiers[0]) is None
    store.clear()
    assert store.search() == []
    store.close()

    legacy = Path(directory) / "legacy.sqlite3"
    with closing(sqlite3.connect(legacy)) as database, database:
        database.executescript("""
            CREATE TABLE history (
                id INTEGER PRIMARY KEY, created_at TEXT NOT NULL, source TEXT NOT NULL, source_spans TEXT NOT NULL,
                result TEXT NOT NULL, result_spans TEXT NOT NULL, target TEXT NOT NULL, model_label TEXT NOT NULL,
                kind TEXT NOT NULL, favourite INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE cache (key TEXT PRIMARY KEY, result TEXT NOT NULL, result_spans TEXT NOT NULL,
                                accessed INTEGER NOT NULL);
            INSERT INTO history VALUES (1, '2026-11-23T00:00:00+00:00', 'old source', '[]', 'old result', '[]',
                                        'en', 'old model', 'translation', 1);
            INSERT INTO cache VALUES ('old-key', 'old cached result', '[]', 123);
        """)
    migrated = HistoryStore(legacy)
    assert migrated.get(1).favourite and migrated.get(1).segments == ()
    assert migrated.cache_get("old-key").text == "old cached result"
    assert migrated.cache_segments("old-key") == ()
    migrated.cache_put("old-key", result, segments=segments)
    assert migrated.cache_segments("old-key") == segments
    identifier = migrated.record(source, result, "zh", "new model", segments=segments)
    assert migrated.get(identifier).segments == segments
    assert migrated.get(1).source.text == "old source"
    migrated.close()

print("History retention/favourites, rich cache identity, concurrent writes, exports, and segment migration passed.")

"""Local translation history and a bounded cache of complete rich results."""

from contextlib import contextmanager
from dataclasses import asdict, dataclass, is_dataclass
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import time

from rich_text import RichText, StyleSpan, as_rich_text


MAX_HISTORY = 1000
MAX_CACHE = 500
_MAX_TEXT = 200_000


@dataclass(frozen=True, slots=True)
class HistoryRecord:
    id: int
    created_at: str
    source: RichText
    result: RichText
    target: str
    model_label: str
    kind: str
    favourite: bool
    segments: tuple[tuple[RichText, RichText], ...] = ()


def _json_value(value):
    if is_dataclass(value):
        return asdict(value)
    if isinstance(value, (set, frozenset)):
        return sorted(value)
    if isinstance(value, Path):
        return str(value)
    raise TypeError(f"Unsupported cache identity type: {type(value).__name__}")


def cache_key(content, target, model_identity, prompt_template, glossary):
    """Include every translation-affecting input without saving its plaintext."""
    value = {
        "version": 2,
        "source": as_rich_text(content),
        "target": target,
        "model": model_identity,
        "prompt": prompt_template,
        "glossary": glossary,
    }
    encoded = json.dumps(value, sort_keys=True, ensure_ascii=False, default=_json_value, separators=(",", ":"))
    return hashlib.sha256(encoded.encode("utf-8")).hexdigest()


def _spans_json(content):
    return json.dumps([[span.start, span.end, sorted(span.styles)] for span in content.spans], ensure_ascii=False)


def _segments_json(segments):
    values = []
    length = 0
    for source, result in segments or ():
        source, result = as_rich_text(source), as_rich_text(result)
        length += len(source.text) + len(result.text)
        if length > _MAX_TEXT * 2 or len(values) >= 10_000:
            return "[]"
        values.append([source.text, _spans_json(source), result.text, _spans_json(result)])
    return json.dumps(values, ensure_ascii=False)


def _segments(value):
    try:
        rows = json.loads(value)
        if not isinstance(rows, list) or len(rows) > 10_000:
            return ()
        return tuple((_rich(source, source_spans), _rich(result, result_spans))
                     for source, source_spans, result, result_spans in rows)
    except (ValueError, TypeError, RecursionError):
        return ()


def _rich(text, spans_json):
    if not isinstance(text, str) or len(text) > _MAX_TEXT:
        raise ValueError("Invalid stored text")
    spans = []
    values = json.loads(spans_json)
    if not isinstance(values, list):
        raise ValueError("Invalid stored styles")
    for value in values:
        if (not isinstance(value, list) or len(value) != 3
                or type(value[0]) is not int or type(value[1]) is not int
                or not isinstance(value[2], list) or not all(isinstance(style, str) for style in value[2])):
            raise ValueError("Invalid stored style")
        spans.append(StyleSpan(value[0], value[1], frozenset(value[2])))
    return RichText(text, tuple(spans))


def _history_record(row):
    return HistoryRecord(
        id=row["id"], created_at=row["created_at"], source=_rich(row["source"], row["source_spans"]),
        result=_rich(row["result"], row["result_spans"]), target=row["target"],
        model_label=row["model_label"], kind=row["kind"], favourite=bool(row["favourite"]),
        segments=_segments(row["segments"]),
    )


class HistoryStore:
    def __init__(self, path=None):
        directory = Path(os.getenv("LOCALAPPDATA") or Path.home() / "AppData" / "Local")
        self.path = Path(path) if path is not None else directory / "HyMT-Translate" / "translations.sqlite3"
        try:
            self.path.parent.mkdir(parents=True, exist_ok=True)
        except OSError as error:
            raise OSError("无法创建翻译记录目录。") from error
        with self._connection() as database:
            database.execute("PRAGMA journal_mode=WAL")
            database.executescript("""
                CREATE TABLE IF NOT EXISTS history (
                    id INTEGER PRIMARY KEY,
                    created_at TEXT NOT NULL,
                    source TEXT NOT NULL,
                    source_spans TEXT NOT NULL,
                    result TEXT NOT NULL,
                    result_spans TEXT NOT NULL,
                    target TEXT NOT NULL,
                    model_label TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    favourite INTEGER NOT NULL DEFAULT 0,
                    segments TEXT NOT NULL DEFAULT '[]'
                );
                CREATE TABLE IF NOT EXISTS cache (
                    key TEXT PRIMARY KEY,
                    result TEXT NOT NULL,
                    result_spans TEXT NOT NULL,
                    accessed INTEGER NOT NULL,
                    segments TEXT NOT NULL DEFAULT '[]'
                );
                CREATE INDEX IF NOT EXISTS cache_accessed ON cache(accessed);
            """)
            for table in ("history", "cache"):
                fields = {row["name"] for row in database.execute(f"PRAGMA table_info({table})")}
                if "segments" not in fields:
                    database.execute(f"ALTER TABLE {table} ADD COLUMN segments TEXT NOT NULL DEFAULT '[]'")

    @contextmanager
    def _connection(self):
        database = None
        try:
            database = sqlite3.connect(self.path, timeout=2)
            database.row_factory = sqlite3.Row
            with database:
                yield database
        except sqlite3.Error as error:
            raise OSError("无法读写翻译记录，请检查应用数据目录。") from error
        finally:
            if database is not None:
                database.close()

    def record(self, source, result, target, model_label, *, kind="translation", segments=None):
        source, result = as_rich_text(source), as_rich_text(result)
        if not source.text.strip() or not result.text.strip():
            return None
        if max(len(source.text), len(result.text)) > _MAX_TEXT:
            return None
        created_at = datetime.now(timezone.utc).isoformat(timespec="seconds")
        with self._connection() as database:
            cursor = database.execute("""
                INSERT INTO history (created_at, source, source_spans, result, result_spans, target, model_label,
                                     kind, segments)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
            """, (created_at, source.text, _spans_json(source), result.text, _spans_json(result),
                  target, model_label, kind, _segments_json(segments)))
            identifier = cursor.lastrowid
            # Favourites stay pinned. When all retained rows are favourites, skip the new row.
            database.execute("""
                DELETE FROM history WHERE id IN (
                    SELECT id FROM history WHERE favourite = 0 ORDER BY id ASC
                    LIMIT MAX(0, (SELECT COUNT(*) FROM history) - ?)
                )
            """, (MAX_HISTORY,))
            retained = database.execute("SELECT 1 FROM history WHERE id = ?", (identifier,)).fetchone()
            return identifier if retained else None

    def search(self, query="", *, favourites=False, kind=None, limit=200):
        query = query.strip()[:1000]
        escaped = query.replace("\\", "\\\\").replace("%", "\\%").replace("_", "\\_")
        match = f"%{escaped}%"
        with self._connection() as database:
            rows = database.execute("""
                SELECT * FROM history
                WHERE (? = 0 OR favourite = 1)
                    AND (? = '' OR kind = ?)
                    AND (source LIKE ? ESCAPE '\\' OR result LIKE ? ESCAPE '\\' OR model_label LIKE ? ESCAPE '\\')
                ORDER BY id DESC LIMIT ?
            """, (int(favourites), kind or "", kind or "", match, match, match,
                  max(1, min(MAX_HISTORY, int(limit))))).fetchall()
        records = []
        for row in rows:
            try:
                records.append(_history_record(row))
            except (ValueError, TypeError, RecursionError):
                continue
        return records

    def get(self, identifier):
        with self._connection() as database:
            row = database.execute("SELECT * FROM history WHERE id = ?", (identifier,)).fetchone()
        try:
            return _history_record(row) if row is not None else None
        except (ValueError, TypeError, RecursionError):
            return None

    def set_favourite(self, identifier, enabled):
        with self._connection() as database:
            database.execute("UPDATE history SET favourite = ? WHERE id = ?", (int(bool(enabled)), identifier))

    def delete(self, identifier):
        with self._connection() as database:
            database.execute("DELETE FROM history WHERE id = ?", (identifier,))

    def clear(self):
        with self._connection() as database:
            database.execute("DELETE FROM history")

    def cache_get(self, key):
        with self._connection() as database:
            row = database.execute("SELECT result, result_spans FROM cache WHERE key = ?", (key,)).fetchone()
            if row is None:
                return None
            try:
                result = _rich(row["result"], row["result_spans"])
            except (ValueError, TypeError, RecursionError):
                database.execute("DELETE FROM cache WHERE key = ?", (key,))
                return None
            database.execute("UPDATE cache SET accessed = ? WHERE key = ?", (time.time_ns(), key))
            return result

    def cache_segments(self, key):
        with self._connection() as database:
            row = database.execute("SELECT segments FROM cache WHERE key = ?", (key,)).fetchone()
        return _segments(row["segments"]) if row is not None else ()

    def cache_put(self, key, result, *, segments=None):
        result = as_rich_text(result)
        if not result.text.strip() or len(result.text) > _MAX_TEXT:
            return
        with self._connection() as database:
            database.execute("""
                INSERT INTO cache (key, result, result_spans, accessed, segments) VALUES (?, ?, ?, ?, ?)
                ON CONFLICT(key) DO UPDATE SET result = excluded.result, result_spans = excluded.result_spans,
                    accessed = excluded.accessed, segments = excluded.segments
            """, (key, result.text, _spans_json(result), time.time_ns(), _segments_json(segments)))
            database.execute("""
                DELETE FROM cache WHERE key IN (
                    SELECT key FROM cache ORDER BY accessed DESC LIMIT -1 OFFSET ?
                )
            """, (MAX_CACHE,))

    def clear_cache(self):
        with self._connection() as database:
            database.execute("DELETE FROM cache")

    def close(self):
        """Connections are scoped to each operation and already closed."""

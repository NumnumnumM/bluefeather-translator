"""Exercise named model migration, protected secrets, and failed-write rollback."""

import json
import sys
from dataclasses import replace
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).with_name("selection_translate")))

from model_profiles import ModelProfilesStore
from model_settings import CloudSettings, ModelSettings


with TemporaryDirectory() as folder:
    directory = Path(folder)
    path = directory / "profiles.json"
    local = ModelSettings(model_path=directory / "custom.gguf", prompt_template="Translate {text} to {target_language}.")
    store = ModelProfilesStore(local, "cpu", directory=directory, path=path)
    assert store.current().settings == local and store.current().inference_device == "cpu"
    assert not path.exists()
    store.commit(local, "cpu")
    cloud = replace(local, backend="cloud", cloud=CloudSettings("https://example.com/v1", "example-model", "test-key"))
    store.commit(cloud, "auto", name="论文翻译")
    assert "test-key" not in path.read_text(encoding="utf-8")
    reloaded = ModelProfilesStore(ModelSettings(), directory=directory, path=path)
    assert reloaded.active_name == "论文翻译" and reloaded.current().settings == cloud
    assert reloaded.get("默认配置").settings == local

    before, active = path.read_bytes(), store.current()
    with patch("model_profiles.os.replace", side_effect=OSError("synthetic write failure")):
        try:
            store.commit(local, "cpu", name="失败的配置")
        except OSError:
            pass
        else:
            raise AssertionError("Write failure was swallowed")
    assert path.read_bytes() == before and store.current() == active
    assert "失败的配置" not in store.names()
    for invalid in ("", "a" * 41, "line\nbreak", "\0"):
        try:
            store.commit(local, "cpu", name=invalid)
        except ValueError:
            pass
        else:
            raise AssertionError("Invalid profile name was accepted")
    try:
        store.commit(replace(cloud, cloud=CloudSettings()), "auto")
    except ValueError:
        pass
    else:
        raise AssertionError("Incomplete cloud config was activated")
    assert path.read_bytes() == before

    store.rename("技术资料")
    store.commit(local, "cpu", name="默认配置")
    store.delete("技术资料")
    assert store.names() == ("默认配置",)
    try:
        store.delete("默认配置")
    except ValueError:
        pass
    else:
        raise AssertionError("Active profile was removed")

    # A key encrypted for another origin stays editable, and its ciphertext is preserved.
    store.commit(cloud, "auto", name="暂不可用")
    data = json.loads(path.read_text(encoding="utf-8"))
    data["profiles"][-1]["cloud"]["base_url"] = "https://other.example/v1"
    encrypted = data["profiles"][-1]["cloud"]["api_key_dpapi"]
    path.write_text(json.dumps(data), encoding="utf-8")
    damaged = ModelProfilesStore(ModelSettings(), directory=directory, path=path)
    assert damaged.current().settings.cloud.credential_unavailable
    damaged.commit(local, "cpu", name="默认配置")
    snapshot = json.loads(path.read_text(encoding="utf-8"))
    assert snapshot["profiles"][-1]["cloud"]["api_key_dpapi"] == encrypted
    assert not list(directory.glob(".model-profiles-*.tmp"))
print("Model profile migration, selection, encrypted keys, CRUD and atomic rollback passed.")

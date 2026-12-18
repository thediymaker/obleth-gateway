"""
Build-time model fetch: one resolved commit for every download and revision.txt.

A fake `huggingface_hub` stands in for the Hub, so no network is needed.
"""
import os
import sys
import types

import pytest

import fetch_model

COMMIT = "0123456789abcdef0123456789abcdef01234567"


@pytest.fixture()
def hub(monkeypatch, tmp_path):
    """A Hub whose `main` is COMMIT; records each download's revision."""
    calls = {"info": [], "downloads": []}

    def model_info(repo_id, revision=None):
        calls["info"].append((repo_id, revision))
        if revision not in (None, "main", COMMIT):
            raise RuntimeError(f"no revision {revision}")
        return types.SimpleNamespace(sha=COMMIT)

    def hf_hub_download(repo_id, filename, revision=None):
        calls["downloads"].append((filename, revision))
        path = tmp_path / "hub" / filename.replace("/", "_")
        path.parent.mkdir(exist_ok=True)
        path.write_text(f"{filename}@{revision}")
        return str(path)

    module = types.ModuleType("huggingface_hub")
    module.model_info = model_info
    module.hf_hub_download = hf_hub_download
    monkeypatch.setitem(sys.modules, "huggingface_hub", module)
    return calls


def run(monkeypatch, out_dir, *args):
    monkeypatch.setattr(sys, "argv", ["fetch_model.py", "--out-dir", str(out_dir), *args])
    fetch_model.main()


@pytest.mark.parametrize("revision", ["", "main", COMMIT])
def test_every_file_comes_from_the_one_resolved_commit(hub, monkeypatch, tmp_path, revision):
    out = tmp_path / "models"
    run(monkeypatch, out, "--model-id", "org/model", "--revision", revision)

    assert len(hub["info"]) == 1, "resolved once"
    assert [rev for _, rev in hub["downloads"]] == [COMMIT, COMMIT]
    assert (out / "revision.txt").read_text() == COMMIT
    assert sorted(os.listdir(out)) == ["model.onnx", "revision.txt", "tokenizer.json"]


def test_an_unresolvable_revision_fails_the_build(hub, monkeypatch, tmp_path):
    with pytest.raises(SystemExit, match="Cannot resolve"):
        run(monkeypatch, tmp_path / "models", "--revision", "no-such-branch")
    assert hub["downloads"] == [], "nothing fetched"

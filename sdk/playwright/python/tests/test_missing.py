"""What `prepare` says when fcvm cannot be run. Needs no VM."""

import pytest

from fcvm_playwright.sync_api import Error
from fcvm_playwright._vm import prepare


def test_an_fcvm_bin_that_is_not_there(monkeypatch, tmp_path, capfd):
    monkeypatch.setenv("XDG_CACHE_HOME", str(tmp_path))
    monkeypatch.setenv("FCVM_BIN", str(tmp_path / "nope" / "fcvm"))
    with pytest.raises(Error, match="FCVM_BIN") as refused:
        prepare()
    assert str(tmp_path / "nope" / "fcvm") in str(refused.value)
    assert "https://github.com/ejc3/fcvm" in str(refused.value)
    assert "preparing" not in capfd.readouterr().err

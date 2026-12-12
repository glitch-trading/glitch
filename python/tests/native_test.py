import json
from importlib.metadata import version
from pathlib import Path
from subprocess import check_output
from typing import Any

import glitch
import pytest


def test_native_import_and_version() -> None:
    assert glitch.__version__ == version("glitch")
    assert glitch._native.ping() == "pong"


def test_ping_rejects_an_argument() -> None:
    ping: Any = glitch._native.ping
    with pytest.raises(TypeError):
        ping("unexpected")


def test_native_library_contents() -> None:
    library = Path(glitch._native.__file__)
    assert library.name.endswith(".abi3.so")
    symbols = check_output(["strings", str(library)]).lower()
    for forbidden in (b"hyper::", b"/hyper-", b"5hyper", b"reqwest", b"tokio", b"alloy"):
        assert forbidden not in symbols
    assert (library.parent / "py.typed").is_file()
    assert (library.parent / "_native.pyi").is_file()


def test_validation_plan_uses_frozen_configuration() -> None:
    declaration, digest = glitch._native.freeze_study("""
        id = "synthetic"
        declared_trials = 1
        splitter = "label_intervals"
        cost_cases = ["fixture"]
        delays = []
        controls = []
        [thresholds]
        minimum = "1"
        [grid]
        candidate = ["example"]
        [layers]
        [validation]
        groups = 3
        test_groups = 1
        initial_train_groups = 1
        embargo_ms = 10
        max_label_horizon_ms = 5
    """)
    actual, plan = glitch._native.plan_validation(declaration.encode(), [(0, 5), (5, 6), (50, 51)])
    assert actual == digest
    result = json.loads(plan)
    assert result["walk_forward"][0]["train"] == []
    assert result["cpcv"][0]["train"] == [2]
    assert result["paths"] == [[0, 1, 2]]

import re
import subprocess
import tomllib
from pathlib import Path

import pytest

from tools.boundary.source import scan_python, scan_rust

ROOT = Path(__file__).resolve().parents[2]


@pytest.mark.parametrize(
    "source",
    [
        "import quant.execution as execution",
        "from quant import wallet",
        "from quant.wallet import load",
        "importlib.import_module('quant.execution')",
        "open('./state/orders.db')",
        r"open(r'C:\data\state\orders.db')",
        "Path.cwd() / 'state' / 'orders.db'",
        "open(f'state/{name}')",
        "open('state' + '/' + name)",
        "Path('wallet.json').read_text()",
        "os.getenv('HYPERLIQUID_PRIVATE_KEY')",
    ],
)
def test_python_rejects_research_boundary_violations(source: str) -> None:
    assert scan_python(source)


def test_python_allows_relative_bindings_and_external_research_paths() -> None:
    assert scan_python("from . import _native\nopen('results/run.json')") == []


@pytest.mark.parametrize("marker", ["PRIVATE_KEY", "wallet.json", "state/", "HYPERLIQUID_", "POLYMARKET_"])
def test_rust_rejects_markers_outside_reviewed_files(tmp_path: Path, marker: str) -> None:
    source = tmp_path / "crates/glitch-lab/src/lib.rs"
    source.parent.mkdir(parents=True)
    source.write_text(f'const VALUE: &str = "{marker}";', encoding="utf-8")
    assert scan_rust(tmp_path, {}) == [f"crates/glitch-lab/src/lib.rs:1: {marker}"]


def test_rust_exceptions_are_file_and_marker_specific(tmp_path: Path) -> None:
    source = tmp_path / "crates/glitch-exec-hl/src/lib.rs"
    source.parent.mkdir(parents=True)
    source.write_text('const VALUE: &str = "HYPERLIQUID_PRIVATE_KEY";', encoding="utf-8")
    relative = source.relative_to(tmp_path).as_posix()
    assert scan_rust(tmp_path, {relative: ["PRIVATE_KEY"]}) == [f"{relative}:1: HYPERLIQUID_"]


def test_rust_cannot_allow_list_a_research_crate(tmp_path: Path) -> None:
    with pytest.raises(ValueError, match="invalid Rust source exception"):
        scan_rust(tmp_path, {"crates/glitch-lab/src/lib.rs": ["PRIVATE_KEY"]})


@pytest.mark.parametrize(
    ("crate", "prefix"),
    [
        ("glitch-exec-hl", "GLITCH_EVM_KEY_"),
        ("glitch-exec-pm", "GLITCH_EVM_KEY_"),
        ("glitch-cli", "GLITCH_EVM_KEY_"),
        ("glitch-exec-evm", "HYPERLIQUID_"),
        ("glitch-exec-evm", "POLYMARKET_"),
    ],
)
def test_rust_cannot_allow_list_cross_boundary_credentials(tmp_path: Path, crate: str, prefix: str) -> None:
    with pytest.raises(ValueError, match="invalid Rust source exception"):
        scan_rust(tmp_path, {f"crates/{crate}/src/lib.rs": [prefix]})


def test_rust_workspace_source_boundary() -> None:
    allowlist = tomllib.loads((Path(__file__).with_name("rust-allowlist.toml")).read_text(encoding="utf-8"))
    assert scan_rust(ROOT, allowlist["files"]) == []


def test_python_wheel_source_boundary() -> None:
    failures = [
        f"{source.relative_to(ROOT)}:{failure}"
        for source in sorted((ROOT / "python/src/glitch").rglob("*"))
        if source.suffix in {".py", ".pyi"}
        for failure in scan_python(source.read_text(encoding="utf-8"))
    ]
    assert failures == []


def test_lab_console_dependency_boundary() -> None:
    allowed = set(
        """
        glitch-py glitch-lab glitch-num glitch-canon glitch-store
        glitch-polymarket glitch-stats glitch-engine glitch-data glitch-web glitch-worker glitch-risk
        adler2 autocfg base64 bigdecimal bitflags block-buffer cc cfg-if const-oid cpufeatures crypto-common
        crc32fast dec decnumber-sys digest errno fallible-iterator fallible-streaming-iterator fastrand
        find-msvc-tools flate2 getrandom heck hex hybrid-array itoa libc libsqlite3-sys
        libm linux-raw-sys memchr miniz_oxide num-bigint num-integer num-traits
        once_cell paste percent-encoding pkg-config ppv-lite86 proc-macro2
        pyo3 pyo3-build-config pyo3-ffi pyo3-macros pyo3-macros-backend quote
        rand_chacha rand_core rusqlite rustix ryu ryu-js serde serde_core serde_derive serde_json
        serde_json_canonicalizer serde_spanned sha2 shlex simd-adler32 smallvec static_assertions
        syn target-lexicon tempfile thiserror thiserror-impl toml toml_datetime
        toml_parser typenum unicode-ident vcpkg winnow zerocopy zmij
        """.split()
    )
    tree = subprocess.run(
        [
            "cargo",
            "tree",
            "--locked",
            "--offline",
            "-p",
            "glitch-py",
            "-e",
            "normal,build",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ],
        cwd=ROOT,
        check=True,
        text=True,
        stdout=subprocess.PIPE,
    )
    packages = {line.split(maxsplit=1)[0] for line in tree.stdout.splitlines() if line}
    assert packages <= allowed, sorted(packages - allowed)


def test_lab_viewer_transport_only_accepts_inbound_connections() -> None:
    lab = ROOT / "crates" / "glitch-lab" / "src"
    transport = lab / "viewer" / "http.rs"
    for source in lab.rglob("*.rs"):
        text = source.read_text(encoding="utf-8")
        for marker in (
            "glitch_collect",
            "glitch_journal",
            "glitch_exec",
            "UdpSocket",
            "ToSocketAddrs",
            "TcpStream::",
            ".connect(",
            "std::os::",
            "unsafe {",
        ):
            assert marker not in text, (source, marker)
        if source.is_relative_to(lab / "viewer"):
            assert "std::process" not in text
        if source != transport:
            assert "TcpListener" not in text
            assert "TcpStream" not in text
    assert "TcpListener::bind(bind)" in transport.read_text(encoding="utf-8")


def test_worker_os_calls_are_limited_to_process_supervision() -> None:
    worker = ROOT / "crates" / "glitch-worker" / "src"
    for source in sorted(worker.rglob("*.rs")):
        text = source.read_text(encoding="utf-8")
        assert "use libc" not in text, source
        assert "std::net" not in text, source
        calls = set(re.findall(r"libc::([a-zA-Z_0-9]+)\s*\(", text))
        assert calls <= {"getrlimit", "setrlimit", "waitid", "killpg"}, (source, calls)

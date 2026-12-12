from __future__ import annotations

import ctypes
import os
import sys

import pytest

from glitch.sandbox._worker import _allowed_syscalls


@pytest.fixture
def seccomp() -> ctypes.CDLL:
    if sys.platform != "linux":
        pytest.skip("The strategy worker requires Linux")
    try:
        return ctypes.CDLL("libseccomp.so.2")
    except OSError as error:
        pytest.skip(f"The strategy worker requires libseccomp: {error}")


@pytest.mark.parametrize("machine", [None, "x86_64", "aarch64"], ids=["native", "x86_64", "aarch64"])
def test_worker_filter_names_resolve_for_architecture(seccomp: ctypes.CDLL, machine: str | None) -> None:
    seccomp.seccomp_arch_resolve_name.argtypes = [ctypes.c_char_p]
    seccomp.seccomp_arch_resolve_name.restype = ctypes.c_uint32
    seccomp.seccomp_syscall_resolve_name_arch.argtypes = [ctypes.c_uint32, ctypes.c_char_p]
    seccomp.seccomp_syscall_resolve_name_arch.restype = ctypes.c_int
    arch = 0
    if machine is not None:
        arch = seccomp.seccomp_arch_resolve_name(machine.encode())
        assert arch != 0

    names = [*_allowed_syscalls(machine if machine is not None else os.uname().machine), b"fcntl"]
    assert [name for name in names if seccomp.seccomp_syscall_resolve_name_arch(arch, name) < 0] == []


def test_worker_filter_rejects_unsupported_architecture() -> None:
    with pytest.raises(RuntimeError):
        _allowed_syscalls("unknown")

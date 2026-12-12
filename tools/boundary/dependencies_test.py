import json
import subprocess
import tomllib
from collections import deque
from pathlib import Path
from typing import TypedDict

import pytest

ROOT = Path(__file__).resolve().parents[2]
NETWORK_OWNERS = {"glitch-collect", "glitch-feeds", "glitch-host"}


class Package(TypedDict):
    id: str
    name: str


class Node(TypedDict):
    id: str
    dependencies: list[str]


class Resolve(TypedDict):
    nodes: list[Node]


class Metadata(TypedDict):
    packages: list[Package]
    resolve: Resolve
    workspace_members: list[str]


def execution_crate(name: str) -> bool:
    return name == "glitch-journal" or name.startswith(("glitch-exec-", "alloy"))


def outbound_crate(name: str) -> bool:
    return name in NETWORK_OWNERS | {"reqwest", "hyper", "tokio", "rustls"} or name.startswith(
        ("hyper-", "tokio-", "rustls-")
    )


def violations(metadata: Metadata) -> list[str]:
    names = {package["id"]: package["name"] for package in metadata["packages"]}
    graph = {node["id"]: node["dependencies"] for node in metadata["resolve"]["nodes"]}
    failures: list[str] = []
    for member in metadata["workspace_members"]:
        member_name = names[member]
        if member_name in {"glitch-cli", "glitch-journal"}:
            continue
        executor = member_name.startswith("glitch-exec-")
        pending: deque[tuple[tuple[str, ...], bool]] = deque([((member,), False)])
        seen = {(member, False)}
        while pending:
            path, via_feeds = pending.popleft()
            package_id = path[-1]
            name = names[package_id]
            cross_executor = (
                package_id != member
                and executor
                and (
                    (member_name == "glitch-exec-evm" and (name.startswith("glitch-exec-") or name == "glitch-cli"))
                    or name == "glitch-exec-evm"
                )
            )
            network_allowed = member_name in NETWORK_OWNERS or (member_name == "glitch-mev" and via_feeds)
            if cross_executor or (
                not executor
                and (execution_crate(name) or name == "glitch-cli" or (not network_allowed and outbound_crate(name)))
            ):
                failures.append(" -> ".join(names[step] for step in path))
                continue
            for dependency in graph[package_id]:
                through_feeds = member_name == "glitch-mev" and (via_feeds or names[dependency] == "glitch-feeds")
                visit = (dependency, through_feeds)
                if visit not in seen:
                    seen.add(visit)
                    pending.append(((*path, dependency), through_feeds))
    return sorted(failures)


@pytest.fixture(scope="module")
def workspace_metadata() -> Metadata:
    result = subprocess.run(
        ["cargo", "metadata", "--locked", "--offline", "--all-features", "--format-version", "1"],
        cwd=ROOT,
        check=True,
        capture_output=True,
        text=True,
    )
    metadata: Metadata = json.loads(result.stdout)
    return metadata


def test_workspace_execution_dependency_boundary(workspace_metadata: Metadata) -> None:
    assert violations(workspace_metadata) == []


def test_parity_stays_out_of_the_binding_workspace(workspace_metadata: Metadata) -> None:
    assert "glitch-parity" not in {package["name"] for package in workspace_metadata["packages"]}


@pytest.mark.parametrize(
    ("research_dependencies", "expected"),
    [
        ([], []),
        (["journal-id"], ["glitch-viewer -> glitch-journal"]),
        (["helper-id"], ["glitch-viewer -> helper -> glitch-exec-future"]),
        (["network-id"], ["glitch-viewer -> tokio-rustls"]),
    ],
)
def test_dependency_checker(
    research_dependencies: list[str],
    expected: list[str],
) -> None:
    metadata: Metadata = {
        "packages": [
            {"id": "viewer-id", "name": "glitch-viewer"},
            {"id": "cli-id", "name": "glitch-cli"},
            {"id": "helper-id", "name": "helper"},
            {"id": "journal-id", "name": "glitch-journal"},
            {"id": "exec-id", "name": "glitch-exec-future"},
            {"id": "network-id", "name": "tokio-rustls"},
        ],
        "workspace_members": ["viewer-id", "cli-id", "journal-id", "exec-id"],
        "resolve": {
            "nodes": [
                {"id": "viewer-id", "dependencies": research_dependencies},
                {"id": "cli-id", "dependencies": ["journal-id"]},
                {"id": "helper-id", "dependencies": ["exec-id"]},
                {"id": "journal-id", "dependencies": []},
                {"id": "exec-id", "dependencies": ["journal-id"]},
                {"id": "network-id", "dependencies": []},
            ]
        },
    }
    assert violations(metadata) == expected


@pytest.mark.parametrize(
    ("member", "edges", "expected"),
    [
        ("glitch-mev", {"glitch-mev": ["glitch-exec-evm"]}, ["glitch-mev -> glitch-exec-evm"]),
        (
            "glitch-mev",
            {"glitch-mev": ["helper"], "helper": ["glitch-exec-evm"]},
            ["glitch-mev -> helper -> glitch-exec-evm"],
        ),
        ("glitch-mev", {"glitch-mev": ["alloy-primitives"]}, ["glitch-mev -> alloy-primitives"]),
        ("glitch-feeds", {"glitch-feeds": ["alloy-rlp"]}, ["glitch-feeds -> alloy-rlp"]),
        ("glitch-chain", {"glitch-chain": ["glitch-feeds"]}, ["glitch-chain -> glitch-feeds"]),
        ("glitch-mev", {"glitch-mev": ["reqwest"]}, ["glitch-mev -> reqwest"]),
        (
            "glitch-mev",
            {"glitch-mev": ["glitch-chain", "glitch-feeds"], "glitch-feeds": ["reqwest"]},
            [],
        ),
        (
            "glitch-mev",
            {
                "glitch-mev": ["glitch-feeds", "helper"],
                "glitch-feeds": ["helper"],
                "helper": ["reqwest"],
            },
            ["glitch-mev -> helper -> reqwest"],
        ),
        (
            "glitch-lab",
            {"glitch-lab": ["glitch-mev"], "glitch-mev": ["glitch-feeds"]},
            ["glitch-lab -> glitch-mev -> glitch-feeds"],
        ),
        (
            "glitch-exec-evm",
            {"glitch-exec-evm": ["glitch-exec-hl"]},
            ["glitch-exec-evm -> glitch-exec-hl"],
        ),
        (
            "glitch-exec-pm",
            {"glitch-exec-pm": ["helper"], "helper": ["glitch-exec-evm"]},
            ["glitch-exec-pm -> helper -> glitch-exec-evm"],
        ),
    ],
)
def test_mev_dependency_boundary(member: str, edges: dict[str, list[str]], expected: list[str]) -> None:
    packages = {member, *edges, *(dependency for deps in edges.values() for dependency in deps)}
    metadata: Metadata = {
        "packages": [{"id": name, "name": name} for name in sorted(packages)],
        "workspace_members": [member],
        "resolve": {
            "nodes": [{"id": name, "dependencies": edges.get(name, [])} for name in sorted(packages)],
        },
    }
    assert violations(metadata) == expected


def test_lab_invariants_approved_python_runtime_dependencies() -> None:
    with (ROOT / "python" / "pyproject.toml").open("rb") as manifest:
        project = tomllib.load(manifest)["project"]
    assert sorted(project.get("dependencies", [])) == []
    assert {name: sorted(requirements) for name, requirements in project["optional-dependencies"].items()} == {
        "research": ["pyarrow==24.0.0"],
    }

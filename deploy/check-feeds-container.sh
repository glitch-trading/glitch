#!/bin/bash
set -euo pipefail

usage="usage: bash deploy/check-feeds-container.sh [--network]"
case "$#:${1:-}" in
    0:) network=0 ;;
    1:--network) network=1 ;;
    *) echo "$usage" >&2; exit 64 ;;
esac
cd "$(dirname "$0")/.."

export GLITCH_FEEDS_HOST=glitch.test GLITCH_LAB_HOST=lab.test
export COMPOSE_PROFILES=lab
export COMPOSE_PROJECT_NAME=glitch-feeds-smoke-$$
export GLITCH_PROXY_NETWORK="$COMPOSE_PROJECT_NAME-proxy"
export GLITCH_SMOKE_NETWORK=$network
mkdir -p target
work=$(mktemp -d "$PWD/target/container-smoke.XXXXXX")
export COMPOSE_FILE="compose.yaml:deploy/proxy.compose.yaml:deploy/smoke-proxy.compose.yaml:$work/smoke.compose.yaml"
export GLITCH_FEEDS_PROXY_TOKEN_FILE="$work/token"
export GLITCH_LAB_PROXY_TOKEN_FILE="$work/lab-token"
export GLITCH_SMOKE_HOST_PATH="$work/host-only"
proxy_network_created=false

cleanup() {
    local status=$?
    if (( status != 0 )); then docker compose logs --tail 100 feeds lab || true; fi
    docker compose down --volumes --remove-orphans || status=$?
    if "$proxy_network_created"; then docker network rm "$GLITCH_PROXY_NETWORK" >/dev/null || status=$?; fi
    rm -rf -- "$work"
    if (( status == 0 )); then echo "PASS: feeds container check (network=$network)"; else echo "FAIL: feeds container check" >&2; fi
    exit "$status"
}
trap cleanup EXIT

ok() { printf 'ok: %s\n' "$*"; }

openssl rand -hex 32 > "$GLITCH_FEEDS_PROXY_TOKEN_FILE"
openssl rand -hex 32 > "$GLITCH_LAB_PROXY_TOKEN_FILE"
chmod 0444 "$GLITCH_FEEDS_PROXY_TOKEN_FILE" "$GLITCH_LAB_PROXY_TOKEN_FILE"
touch "$GLITCH_SMOKE_HOST_PATH"

if (( network )); then
    echo 'services: {}' > "$work/smoke.compose.yaml"
    docker network create "$GLITCH_PROXY_NETWORK" >/dev/null
else
    printf 'networks:\n  default:\n    internal: true\n' > "$work/smoke.compose.yaml"
    docker network create --internal "$GLITCH_PROXY_NETWORK" >/dev/null
fi
proxy_network_created=true
ok "compose project $COMPOSE_PROJECT_NAME, external network $([[ $network == 1 ]] && echo allowed || echo blocked)"

docker compose build
ok "built feeds, lab and strategy-runner images from deploy/"

if docker compose run --rm --no-deps -T lab > "$work/lab.log" 2>&1; then
    echo "lab started without registry.sqlite3" >&2
    cat "$work/lab.log" >&2
    exit 1
fi
lab_error=$(grep -F 'glitch-lab: No such file or directory' "$work/lab.log") || {
    echo "lab refused to start for an unexpected reason:" >&2
    cat "$work/lab.log" >&2
    exit 1
}
ok "lab refuses to start without registry.sqlite3: $lab_error"

docker compose run --rm --no-deps -T -v "${COMPOSE_PROJECT_NAME}_lab-data:/var/lib/glitch-lab" \
    --entrypoint glitch-lab feeds init --home /var/lib/glitch-lab --json |
    python3 -c 'import json, sys; assert json.load(sys.stdin)["status"] == "initialized"'
ok "created an empty lab registry with glitch-lab init"

docker compose up --wait --wait-timeout 180
ok "feeds, lab, strategy-runner and smoke-proxy are up; healthchecks pass"

docker compose exec -T feeds sh -eux -c '
    test "$(id -u)" = 10001
    grep -Eq "^CapEff:[[:space:]]+0+$" /proc/self/status
    grep -Eq "^NoNewPrivs:[[:space:]]+1$" /proc/self/status
    test ! -S /var/run/docker.sock
    test ! -S /run/docker.sock
    test ! -w /
    test -w /var/lib/glitch
    test -w /run/glitch-runner
'
ok "feeds runs as 10001 with no capabilities, no-new-privileges, read-only root, writable archive and runner socket directory"

docker compose exec -T lab sh -eux -c '
    test "$(id -u)" = 10001
    grep -Eq "^CapEff:[[:space:]]+0+$" /proc/self/status
    grep -Eq "^NoNewPrivs:[[:space:]]+1$" /proc/self/status
    test ! -S /var/run/docker.sock
    test ! -w /
    test ! -w /var/lib/glitch-lab
    test -s /var/lib/glitch-lab/registry.sqlite3
    test ! -e /run/glitch-runner
    test ! -e /run/secrets/feeds-proxy-token
'
docker inspect "$(docker compose ps -q lab)" \
    --format '{{.HostConfig.ReadonlyRootfs}} {{.HostConfig.NanoCpus}} {{.HostConfig.Memory}} {{.HostConfig.PidsLimit}}' |
    grep -Fx 'true 1000000000 536870912 64' >/dev/null
ok "lab runs as 10001 with no capabilities, a read-only registry, no runner socket or feeds token, 1 CPU, 512 MiB, 64 PIDs"

docker compose run --rm --no-deps -T --entrypoint sh strategy-runner -eux -c '
    test "$(id -u)" = 10001
    grep -Eq "^CapEff:[[:space:]]+0+$" /proc/self/status
    grep -Eq "^NoNewPrivs:[[:space:]]+1$" /proc/self/status
    test "$(ls /sys/class/net)" = lo
    test "$(cat /sys/fs/cgroup/memory.max)" = 134217728
    test "$(cat /sys/fs/cgroup/memory.swap.max)" = 0
    test "$(cat /sys/fs/cgroup/pids.max)" = 16
    test "$(cat /sys/fs/cgroup/cpu.max)" = "100000 100000"
    test ! -w /
    test ! -w /run/glitch-runner
    test ! -w /tmp
    test ! -e /var/lib/glitch
    test ! -e /run/secrets
    test ! -S /var/run/docker.sock
    test ! -S /run/docker.sock
'
ok "strategy-runner has loopback only, 128 MiB without swap, 16 PIDs, 1 CPU, no capabilities, no secrets or archive"

docker compose run --rm --no-deps -T --entrypoint python3 strategy-runner -I -S -B - \
    < deploy/check-runner-cgroups.py
ok "strategy-runner cgroup OOM-kills a 192 MiB allocation and refuses a 16th process"

cat > "$work/landlock.compose.yaml" <<'YAML'
services:
  strategy-runner:
    tmpfs:
      - /landlock-probe:rw,noexec,nosuid,nodev,size=4k,mode=0777
YAML
docker compose -f compose.yaml -f "$work/landlock.compose.yaml" run --no-deps --rm -T \
    --entrypoint python3 strategy-runner -I -S -B - < deploy/check-runner-filesystem.py
ok "strategy worker cannot read or create files outside its runtime and refuses to run without Landlock ABI 3"

docker compose exec -T feeds python3 -I -B - < deploy/check-runner-accounting.py
ok "sandbox backtest charges fees and books PnL in decimal"

python3 -I - <<'PY'
import json
import os
import subprocess
import time
from pathlib import Path

network = os.environ["GLITCH_SMOKE_NETWORK"] == "1"
token = Path(os.environ["GLITCH_FEEDS_PROXY_TOKEN_FILE"]).read_text().strip()
lab_token = Path(os.environ["GLITCH_LAB_PROXY_TOKEN_FILE"]).read_text().strip()


def ok(message):
    print(f"ok: {message}", flush=True)


def request(path, status, payload=None, *, host="glitch.test", origin="https://glitch.test",
            credential=token, service="feeds", method="GET", extra_header="", through_proxy=False):
    command = [
        "docker", "compose", "exec", "-T", service, "curl",
        "--silent", "--show-error", "--noproxy", "*", "--max-time", "5",
        "--write-out", "\n%{http_code}", "-H", f"Host: {host}",
    ]
    if method != "GET":
        command += ["-X", method]
    if payload is not None or method != "GET":
        command += ["-H", f"Origin: {origin}"]
    if payload is not None:
        command += ["--json", json.dumps(payload)]
    header = ""
    if credential is not None:
        command += ["-H", "@-"]
        header = f"X-Glitch-Proxy-Token: {credential}\n"
    header += extra_header
    server = "smoke-proxy" if through_proxy else "127.0.0.1"
    response = subprocess.run(
        command + [f"http://{server}:8080{path}"],
        input=header, capture_output=True, check=True, text=True,
    ).stdout
    body, code = response.rsplit("\n", 1)
    assert int(code) == status, (method, path, code, body)
    return body


def mock_markers(value, path="$"):
    if isinstance(value, dict):
        for key, item in value.items():
            if "mock" in key.lower():
                yield f"{path}.{key}"
            yield from mock_markers(item, f"{path}.{key}")
    elif isinstance(value, list):
        for index, item in enumerate(value):
            yield from mock_markers(item, f"{path}[{index}]")
    elif isinstance(value, str) and "mock" in value.lower():
        yield f"{path}={value[:60]!r}"


def live(path, **options):
    body = json.loads(request(path, 200, **options))
    markers = list(mock_markers(body))
    assert not markers, (path, markers)
    return body


proxy = {"through_proxy": True, "credential": "untrusted-client-value"}

health = live("/api/health")
assert set(health) == {"feeds", "live_venues"} and health["feeds"] == [], health
assert health["live_venues"] and all(
    venue["state"] == "disabled" and venue["last_message_ms"] is None and venue["streams"] == []
    for venue in health["live_venues"]
), health
ok(f"/api/health has the live schema: no followed feeds, {len(health['live_venues'])} live venues all disabled")

catalog = live("/api/markets")
assert all(venue["archives"] for market in catalog["markets"] for venue in market["venues"]), catalog
ok(f"/api/markets lists {len(catalog['markets'])} archive-backed markets with no mock fields")
for market in catalog["markets"][:1] + [{"pair": "BTC-USD"}]:
    for suffix in ("", "/depth", "/quotes?size=0.1&window=5m"):
        error = json.loads(request(f"/api/markets/{market['pair']}{suffix}", 404))
        assert error == {"error": "market data source is not enabled"}, error
ok("market detail, depth and quotes answer 404 'market data source is not enabled' with no live source")

assert live("/api/backtests/archives") == {"archives": []}
ok("/api/backtests/archives is empty on a fresh volume")
assert live("/api/backfills") == {"jobs": []}
jobs = live("/api/jobs")
assert jobs["jobs"] == [] and jobs["schedules"] == [], jobs
ok("/api/backfills and /api/jobs are empty on a fresh volume")
feeds = live("/api/feeds")["feeds"]
assert feeds and all(feed["builtin"] and feed["data_age_seconds"] is None for feed in feeds), feeds
ok(f"/api/feeds lists {len(feeds)} configured feeds, none with data")
connectors = {connector["kind"]: connector for connector in live("/api/connectors")["connectors"]}
assert "coinbase_candles" in connectors, sorted(connectors)
ok(f"/api/connectors lists {len(connectors)} connectors including coinbase_candles")
assert live("/api/news/sources") == {"sources": []}
assert live("/api/news")["items"] == []
assert live("/api/companies") == {"companies": [], "enabled": False}
ok("news and companies are empty and disabled")
strategies = {strategy["id"] for strategy in live("/api/strategies")["strategies"]}
assert {"breakout", "funding"} <= strategies, strategies
template = live("/api/strategies/breakout")
ok("built-in strategies breakout and funding are listed")

request("/api/health", 403, host="unexpected.test")
request("/", 403, credential=None)
request("/api/markets", 403, credential=None)
request("/api/markets", 403, credential="0" * 64)
request("/api/markets", 403, extra_header="Origin: https://unexpected.test\n")
request("/api/markets", 405, method="POST")
ok("feeds rejects a missing or wrong token, a foreign Host or Origin with 403 and a POST to a read route with 405")

draft = {"name": "Container smoke test", "source": template["source"]}
request("/api/strategies", 403, draft, credential=None)
request("/api/strategies", 403, draft, credential="0" * 64)
request("/api/strategies", 403, draft, origin="https://unexpected.test")
request("/api/strategies", 403, draft, origin="https://unexpected.test", **proxy)
draft = json.loads(request("/api/strategies", 201, draft, **proxy))
ok("strategy writes need the token and exact Origin; a draft saved through the proxy")

request("/api/feeds", 400, {
    "id": "user-cb-bad", "connector": "coinbase_candles", "instrument": "DOGE-USD",
    "interval_minutes": 60, "start": "2025-01-01",
})
ok("a feed for an instrument the connector does not list is rejected with 400")


def await_job(job_id):
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        job = next(item for item in live("/api/jobs")["jobs"] if item["id"] == job_id)
        if job["state"] not in {"queued", "running"}:
            return job
        time.sleep(0.5)
    raise AssertionError(f"sync job still pending: {job}")


window = "2025-01-01..2025-01-03"
if network:
    feed_id = "user-bn-btc-1h"
    terms = connectors["binance_klines"]["terms_notice"]["version"]
    request("/api/feeds", 201, {
        "id": feed_id, "connector": "binance_klines", "instrument": "BTCUSDT",
        "interval_minutes": 60, "start": "2025-01-01", "terms_acceptance": terms,
    })
else:
    feed_id = "user-cb-btc-1h"
    request("/api/feeds", 201, {
        "id": feed_id, "connector": "coinbase_candles", "instrument": "BTC-USD",
        "interval_minutes": 60, "start": "2025-01-01",
    })
request(f"/api/feeds/{feed_id}/sync", 400, {"period": "2025-01-01..2025-03-01"})
ok(f"created hourly BTC feed {feed_id}; a 60-day sync was rejected")
job = await_job(json.loads(request(f"/api/feeds/{feed_id}/sync", 202, {"period": window}))["job_id"])
detail = live(f"/api/feeds/{feed_id}")
coverage = live(f"/api/feeds/{feed_id}?period=2025-01")["buckets"]
first_hour = 1735689600000 // 60_000
if network:
    assert job["state"] == "done" and job["error"] is None, job
    assert job["buckets_done"] == job["buckets_total"] == 72, job
    assert detail["last_bucket_end"] == 1735948800000 and detail["live_eligible"] is False, detail
    assert coverage["covered"] == [first_hour + 60 * hour for hour in range(72)], coverage["covered"]
    ok(f"backfilled {window} from Binance spot: 72 of 72 hourly buckets covered, last bucket end 2025-01-04T00:00Z")
else:
    assert job["state"] == "failed" and job["buckets_done"] == 0, job
    assert "api.exchange.coinbase.com" in job["error"], job
    assert detail["last_bucket_end"] is None and detail["data_age_seconds"] is None, detail
    assert coverage["covered"] == [], coverage["covered"]
    ok(f"offline sync failed loudly ({job['error'][:70]}...) and covered no buckets")
backtest_path = f"/api/strategies/{draft['id']}/backtests"
trial = {
    "version": draft["version"], "feed_id": feed_id, "start": 1735689600000,
    "end": 1735862400000, "fee_bps": 4.5, "params": None,
}
archives = live("/api/backtests/archives")["archives"]
if network:
    archive, = archives
    assert archive["id"] == feed_id and archive["ranges"] == [[1735689600000, 1735948800000]], archives
    request(backtest_path, 404, trial | {"end": 1735952400000}, **proxy)
    run_id = json.loads(request(backtest_path, 202, trial, **proxy))["backtest_id"]
    deadline = time.monotonic() + 150
    while True:
        run = live(f"/api/backtests/{run_id}")
        if run["state"] not in {"queued", "running"} or time.monotonic() >= deadline:
            break
        time.sleep(0.5)
    assert run["state"] == "done" and len(run["equity"]) == 49 and run["data_sha256"], run
    ok("synced spot feed appears in the backtest catalog and completes a 48-hour API backtest")
else:
    assert archives == []
    request(backtest_path, 404, trial, **proxy)
    ok("failed sync adds no backtest archive and a backtest on the unsynced feed answers 404")

lab = {"service": "lab", "host": "lab.test", "credential": lab_token}
assert 'id="root"' in request("/studies", 200, **lab)
studies = "/api/lab/studies"
assert live(studies, **lab) == {"maker_competition": False, "runs": [], "series_quality": False}
assert "No datasets registered" in request("/api/lab/coverage", 200, **lab)
assert json.loads(request("/api/lab/calibration/missing", 404, **lab)) == {"error": "Run not found"}
ok("lab serves /studies and an empty registry directly")
for report in ("/api/lab/coverage", studies):
    request(report, 403, **(lab | {"credential": None}))
request(studies, 403, **(lab | {"credential": token}))
request(studies, 403, **(lab | {"host": "unexpected.test"}))
request(studies, 403, **lab, extra_header=f"X-Glitch-Proxy-Token: {lab_token}\n")
request(studies, 405, **lab, method="POST", origin="https://lab.test")
ok("lab rejects a missing token, the feeds token, a foreign Host, a duplicated token and POST")
PY

python3 -I - <<'PY'
import json
import os
import subprocess
import time

TRIAL = """
import json, sys, threading
from glitch.sandbox import HOUR_MS, SandboxCancelled, backtest
source = sys.argv[1]
cancel = threading.Event()
if sys.argv[2] == "cancel-on-stdin":
    threading.Thread(target=lambda: sys.stdin.readline() and cancel.set(), daemon=True).start()
bars = [(index * HOUR_MS, "100", "101", "99", "100") for index in range(48)]
try:
    result = json.loads(backtest(
        source, bars, [], None, cancel=cancel, initial_cash="100", exposure="0.25", min_notional="10",
        size_decimals=2, fee_bps="10", slippage_bps="0", credit_funding=True,
    ))
except SandboxCancelled as error:
    print(json.dumps({"state": "cancelled", "error": str(error)}))
except Exception as error:
    print(json.dumps({"state": "failed", "error": f"{type(error).__name__}: {error}"}))
else:
    print(json.dumps({"state": "done", "trades": result["statistics"]["trades"]}))
"""


def ok(message):
    print(f"ok: {message}", flush=True)


def trial_command(source, mode="run"):
    return ["docker", "compose", "exec", "-T", "feeds", "python3", "-I", "-B", "-c", TRIAL, source, mode]


def run_source(name, body):
    source = "from array import array\nclass Test:\n def signal(self, batch, params):\n"
    source += "\n".join("  " + line for line in body.strip().splitlines())
    output = subprocess.run(trial_command(source), capture_output=True, text=True, check=True, timeout=180)
    return json.loads(output.stdout)


def runner_container():
    return subprocess.check_output(
        ["docker", "compose", "ps", "--all", "-q", "strategy-runner"], text=True
    ).strip()


def restart_count():
    return int(subprocess.check_output(
        ["docker", "inspect", "-f", "{{.RestartCount}}", runner_container()], text=True
    ))


def wait_for_restart(previous, count=1):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        current = restart_count()
        if current >= previous + count:
            return current
        time.sleep(0.25)
    raise AssertionError("runner did not exit and restart after its job")


def worker_running(container):
    top = subprocess.run(["docker", "top", container, "-eo", "pid,args"], capture_output=True, text=True)
    return top.returncode == 0 and "/app/worker.py" in top.stdout


before = restart_count()
result = run_source("Flat", "return array('b', [0] * len(batch.candles))")
assert result == {"state": "done", "trades": 0}, result
assert restart_count() >= before + 4, "full run and prefixes shared a runner container lifetime"
ok("a 48-bar probe ran once in full and four prefix replays, each in a fresh runner container")

before = wait_for_restart(before, 5)
result = run_source("Isolation and limits", """
import errno, os, socket, ctypes
assert not os.environ
assert not os.path.exists(HOST_CANARY)
assert not os.path.exists('/var/lib/glitch-lab')
assert not os.path.exists('/var/lib/glitch')
assert not os.path.exists('/run/secrets')
assert not os.path.exists('/var/run/docker.sock')
for attempt in (socket.socket, lambda: socket.socket(socket.AF_UNIX), os.fork):
 try:
  attempt()
 except PermissionError:
  pass
 else:
  raise AssertionError('socket or process creation allowed')
libc = ctypes.CDLL('libc.so.6', use_errno=True)
for name, arguments in (
 ('shmget', (0, 0, 0)), ('msgget', (0, 0)), ('semget', (0, -1, 0)),
 ('mq_open', (b'/invalid/name', 0)), ('memfd_create', (b'probe', 0)),
):
 assert getattr(libc, name)(*arguments) == -1 and ctypes.get_errno() == errno.EPERM
assert os.getppid() == 1
for action in (lambda: os.listdir('/proc/1/fd'), lambda: open('/proc/1/mem', 'r+b')):
 try:
  action()
 except PermissionError:
  pass
 else:
  raise AssertionError('PID 1 is accessible')
for fd in range(3, 64):
 try:
  os.fstat(fd)
 except OSError as error:
  assert error.errno == errno.EBADF
 else:
  raise AssertionError('worker inherited a descriptor')
try:
 open('/app/worker.py', 'wb')
except OSError as error:
 assert error.errno in (errno.EROFS, errno.EACCES)
else:
 raise AssertionError('worker file is writable')
import fcntl, signal
flags = fcntl.fcntl(1, fcntl.F_GETFL)
for command, argument in (
 (fcntl.F_SETOWN, 1), (getattr(fcntl, 'F_SETOWN_EX', 15), 0),
 (fcntl.F_SETSIG, signal.SIGSTOP), (fcntl.F_SETLEASE, fcntl.F_WRLCK),
 (fcntl.F_NOTIFY, 1), (fcntl.F_SETFL, flags | os.O_ASYNC),
):
 try:
  fcntl.fcntl(1, command, argument)
 except PermissionError as error:
  assert error.errno == errno.EPERM
 else:
  raise AssertionError('signal-capable fcntl command allowed')
try:
 bytearray(256 * 1024 * 1024)
except MemoryError:
 pass
else:
 raise AssertionError('address space limit did not apply')
return array('b', [0] * len(batch.candles))
""".replace("HOST_CANARY", repr(os.environ["GLITCH_SMOKE_HOST_PATH"])))
assert result["state"] == "done", result
ok("worker has no env, host paths, secrets, sockets, fork, IPC, PID 1 access, inherited fds or 256 MiB")

before = wait_for_restart(before, 5)
result = run_source("Prefix filesystem and resource isolation", """
import errno, os
stat = os.stat('/tmp')
baseline = (stat.st_ino, stat.st_mtime_ns, stat.st_ctime_ns)
paths = [
 '/tmp', '/', '/app', '/dev', '/dev/mqueue', '/dev/shm', '/dev/pts',
 '/run', '/run/glitch-runner', '/var/tmp', '/proc', '/sys', '/home',
]
if len(batch.candles) == 48:
 pressure = bytearray(b'x') * (8 * 1024 * 1024)
 assert sum(range(1_000_000)) > len(pressure)
 for directory in paths:
  if not os.path.isdir(directory):
   continue
  for index in range(3):
   marker = os.path.join(directory, 'glitch-prefix-marker-' + str(index))
   try:
    with open(marker, 'x') as stream:
     stream.write('full-run state')
   except OSError as error:
    assert error.errno in (errno.EACCES, errno.EROFS, errno.EPERM, errno.ENOENT)
   else:
    raise AssertionError('full pass allocated an inode: ' + marker)
 try:
  os.utime('/tmp', (1, 1))
 except PermissionError:
  pass
 else:
  raise AssertionError('full pass changed scratch timestamps')
for action in (
 lambda: os.listdir('/proc'), lambda: os.listdir('/sys'), lambda: os.listdir('/etc'),
 lambda: open('/proc/self/status'), lambda: open('/etc/passwd'),
 lambda: open('/sys/fs/cgroup/cpu.stat'), lambda: open('/sys/fs/cgroup/memory.current'),
 lambda: open('/sys/fs/cgroup/memory.peak'), lambda: open('/sys/fs/cgroup/memory.events'),
):
 try:
  action()
 except PermissionError:
  pass
 else:
  raise AssertionError('worker read an out-of-policy path')
stat = os.stat('/tmp')
assert (stat.st_ino, stat.st_mtime_ns, stat.st_ctime_ns) == baseline
for directory in paths:
 for index in range(3):
  assert not os.path.exists(os.path.join(directory, 'glitch-prefix-marker-' + str(index)))
return array('b', [0] * len(batch.candles))
""")
assert result["state"] == "done", result
ok("full pass cannot leave files, timestamps or reads behind for the prefix replays")

result = run_source("Kernel metadata cannot carry a lookahead signal", """
import os, time
pairs = [
 ('/proc/1/mountstats', '/proc/1/numa_maps'),
 ('/proc/sys/fs/pipe-max-size', '/proc/sys/fs/pipe-user-pages-soft'),
 ('/sys/class/net/lo/ifalias', '/sys/class/net/lo/addr_assign_type'),
]
if len(batch.candles) == 48:
 for chosen, unused in pairs:
  os.stat(chosen)
 time.sleep(1.2)
 signal = 1
else:
 samples = [(os.stat(chosen).st_ctime_ns, os.stat(unused).st_ctime_ns) for chosen, unused in pairs]
 now = time.time_ns()
 signal = int(any(older < now - 800_000_000 <= recent for older, recent in samples))
return array('b', [signal] * len(batch.candles))
""")
assert result["state"] == "failed" and "Lookahead check failed" in result["error"], result
ok("kernel metadata side channel is caught by the lookahead check")

before = wait_for_restart(before)
container = runner_container()
cancelled = subprocess.Popen(
    trial_command("from array import array\nimport time\nclass Test:\n def signal(self, batch, params):\n  time.sleep(30)", "cancel-on-stdin"),
    stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
)
deadline = time.monotonic() + 14
while not worker_running(container):
    assert time.monotonic() < deadline, "strategy worker did not start"
    time.sleep(0.1)
before = restart_count()
stdout, _ = cancelled.communicate("cancel\n", timeout=30)
result = json.loads(stdout)
assert result["state"] == "cancelled", result
deadline = time.monotonic() + 4
while worker_running(container):
    assert time.monotonic() < deadline, "cancelled worker survived the closed job socket"
    time.sleep(0.1)
wait_for_restart(before)
ok("cancelling a running probe kills the worker and restarts the runner")

for name, source, error in (
    ("Hangs", "import time\ntime.sleep(30)", "wall-clock budget"),
    ("CPU bound", "while True: pass", "before returning valid signals"),
    ("Invalid signals", "return array('b', [2] * len(batch.candles))", "before returning valid signals"),
    ("Wrong return type", "return [0] * len(batch.candles)", "before returning valid signals"),
    ("Oversized result", "return array('b', [0] * 100000)", "before returning valid signals"),
    ("Future data", "return array('b', [int(len(batch.candles) == 48)] * len(batch.candles))",
     "Lookahead check failed"),
):
    result = run_source(name, source)
    assert result["state"] == "failed" and error in result["error"], result
    ok(f"{name.lower()} strategy fails with '{error}'")

flat = "return array('b', [0] * len(batch.candles))"
subprocess.run(["docker", "compose", "stop", "strategy-runner"], check=True)
result = run_source("Runner stopped", flat)
assert result["state"] == "failed" and "no container connected" in result["error"], result
ok("with the runner stopped a probe fails with 'no container connected'")
subprocess.run(
    ["docker", "compose", "exec", "-T", "feeds", "python3", "-I", "-B", "-"],
    input="""
import os
import socket
from pathlib import Path
from glitch.sandbox import _listener_lease
from glitch.sandbox._protocol import SOCKET_PATH

with _listener_lease(Path(SOCKET_PATH)), socket.socket(socket.AF_UNIX) as listener:
    listener.bind(SOCKET_PATH)
    listener.listen()
    os._exit(0)
""",
    text=True,
    check=True,
)
subprocess.run(
    ["docker", "compose", "exec", "-T", "feeds", "test", "-S", "/run/glitch-runner/runner.sock"],
    check=True,
)
subprocess.run(["docker", "compose", "start", "strategy-runner"], check=True)
result = run_source("Recovered", flat)
assert result == {"state": "done", "trades": 0}, result
ok("an orphaned runner socket is recovered without restarting feeds")
PY

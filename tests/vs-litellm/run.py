#!/usr/bin/env python3
"""Compares RelayOrb with LiteLLM Proxy on this machine. Needs Docker and nothing else.

    python3 tests/vs-litellm/run.py [--only relayorb|cluster|litellm] [--part start|speed|budget] [--out results.json]

All gateways get the same CPUs, talk to the same fake provider and use the same prices. `cluster` is
three RelayOrb gateways that share one PostgreSQL ledger. LiteLLM runs with PostgreSQL, Redis and
one worker per CPU, as its production guide says for a single machine. The
fake provider keeps the bill, so overspending is what a provider would really have charged. It stops
generating, and charging, when its connection closes.
"""
import argparse
import json
import pathlib
import secrets
import statistics
import subprocess
import sys
import threading
import time

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent.parent
LITELLM = "ghcr.io/berriai/litellm:v1.115.1"
NETWORK = "vs-litellm"
GATEWAY_CPUS, OTHER_CPUS = "0-3", "4-7"
MASTER = "sk-" + secrets.token_hex(16)
PER_REQUEST = 58 + 500 * 4  # Micros for a 40-word prompt and 500 output tokens.


def docker(*args, check=True):
    done = subprocess.run(["docker", *map(str, args)], capture_output=True, text=True)
    if check and done.returncode:
        sys.exit(f"docker {' '.join(map(str, args))}\n{done.stderr[-3000:]}")
    return done.stdout.strip()


def start(name, *args, cpus=OTHER_CPUS):
    docker("run", "-d", "--name", f"vs-{name}", "--network", NETWORK, "--network-alias", name, "--cpuset-cpus", cpus, *args)


def remove(*names):
    for name in names:
        docker("rm", "-f", "-v", f"vs-{name}", check=False)


def load(**options):
    done = docker("run", "--rm", "--network", NETWORK, "--cpuset-cpus", OTHER_CPUS, "vs-bench", json.dumps(options))
    return json.loads(done.splitlines()[-1])


def http(url, body=None, key=None, method=None):
    """A request from inside the network. Returns the status and the body."""
    script = (
        "import json,sys,urllib.request,urllib.error\n"
        "u,b,k,m=json.loads(sys.argv[1])\n"
        "h={'content-type':'application/json'}\n"
        "if k:h['authorization']='Bearer '+k\n"
        "r=urllib.request.Request(u,json.dumps(b).encode() if b is not None else None,h,method=m)\n"
        "try:\n x=urllib.request.urlopen(r,timeout=30);print(json.dumps([x.status,x.read().decode()]))\n"
        "except urllib.error.HTTPError as e:print(json.dumps([e.code,e.read().decode()]))\n"
        "except Exception as e:print(json.dumps([0,str(e)]))\n"
    )
    done = docker("exec", "vs-helper", "python3", "-c", script, json.dumps([url, body, key, method]))
    return json.loads(done)


def reset(delay_ms):
    http("http://provider:9000/reset", {"delay_ms": delay_ms})


def billed():
    return json.loads(http("http://provider:9000/stats")[1])["billed_micros"]


class Relayorb:
    name = "relayorb"
    url = "http://relayorb:8787/v1/chat/completions"
    containers = ["relayorb"]

    def start(self):
        start(
            "relayorb", "-v", f"{HERE}/relayorb.json:/relayorb.json:ro", "-v", "vs-relayorb:/data",
            "vs-relayorb", "--db", "/data/gateway.db", "gateway", "serve", "--config", "/relayorb.json",
            cpus=GATEWAY_CPUS,
        )

    def stop(self):
        remove("relayorb")
        docker("volume", "rm", "-f", "vs-relayorb", check=False)

    def recorded(self, key):
        """What the gateway thinks this key has spent, in dollars."""
        name, member = self.names[key], self.containers[1 if len(self.containers) > 1 else 0]
        db = [] if len(self.containers) > 1 else ["--db", "/data/gateway.db"]
        out = docker("exec", f"vs-{member}", "relayorb", *db, "gateway", "usage", "--config", "/relayorb.json", "--app", name)
        line = next(line for line in out.splitlines() if line.startswith(name))
        return float(line.split("estimated spend $")[1].split()[0])

    names = {}

    def made(self, name, out):
        key = next((word for word in out.split() if len(word) > 30), None)
        self.names[key] = name
        return key

    def key(self, dollars):
        name = "k" + secrets.token_hex(4)
        out = docker(
            "exec", "vs-relayorb", "relayorb", "--db", "/data/gateway.db", "gateway", "key", "create",
            name, "--config", "/relayorb.json", "--rpm", 1_000_000, "--budget-usd", dollars, check=False,
        )
        return self.made(name, out)


def start_postgres(database):
    start("postgres", "-e", "POSTGRES_PASSWORD=pw", "-e", f"POSTGRES_DB={database}", "postgres:16-alpine")
    while "accepting" not in docker("exec", "vs-postgres", "pg_isready", "-h", "127.0.0.1", "-U", "postgres", check=False):
        time.sleep(0.2)


class Cluster(Relayorb):
    name = "cluster"
    members = ["relayorb", "relayorb2", "relayorb3"]
    url = " ".join(f"http://{member}:8787/v1/chat/completions" for member in members)
    containers = [*members, "postgres"]
    database = "postgres://postgres:pw@postgres:5432/relayorb"

    def start(self):
        start_postgres("relayorb")
        for member in self.members:
            start(
                member, "-v", f"{HERE}/relayorb.json:/relayorb.json:ro", "-e", f"RELAYORB_DB={self.database}",
                "vs-relayorb", "gateway", "serve", "--config", "/relayorb.json", cpus=GATEWAY_CPUS,
            )

    def stop(self):
        remove(*self.containers)

    def key(self, dollars):
        # Any gateway will do, and the first one may have been killed.
        name = "k" + secrets.token_hex(4)
        out = docker(
            "exec", "vs-relayorb2", "relayorb", "gateway", "key", "create", name,
            "--config", "/relayorb.json", "--rpm", 1_000_000, "--budget-usd", dollars, check=False,
        )
        return self.made(name, out)


class Litellm:
    name = "litellm"
    url = "http://litellm:4000/v1/chat/completions"
    containers = ["litellm", "postgres", "redis"]

    def start(self):
        start("redis", "redis:7-alpine")
        start_postgres("litellm")
        start(
            "litellm", "-v", f"{HERE}/litellm.yaml:/app/config.yaml:ro",
            "-e", f"LITELLM_MASTER_KEY={MASTER}", "-e", f"LITELLM_SALT_KEY={MASTER}",
            "-e", "DATABASE_URL=postgresql://postgres:pw@postgres:5432/litellm",
            "-e", "REDIS_HOST=redis", "-e", "REDIS_PORT=6379",
            "-e", "LITELLM_MODE=PRODUCTION", "-e", "LITELLM_LOG=ERROR",
            LITELLM, "--config", "/app/config.yaml", "--port", 4000, "--num_workers", 4,
            cpus=GATEWAY_CPUS,
        )

    def stop(self):
        remove("litellm", "postgres", "redis")

    def key(self, dollars):
        status, body = http("http://litellm:4000/key/generate", {"max_budget": dollars, "models": ["bench"]}, MASTER)
        return json.loads(body)["key"] if status == 200 else None

    def recorded(self, key):
        # It writes spending to the database once a minute.
        time.sleep(75)
        return json.loads(http(f"http://litellm:4000/key/info?key={key}", None, MASTER)[1])["info"]["spend"]


def answers(gateway, key):
    body = {"model": "bench", "max_tokens": 5, "messages": [{"role": "user", "content": "hi"}]}
    return key and all(http(url, body, key)[0] == 200 for url in gateway.url.split())


def ready(gateway, limit=300):
    """Waits until a new key with a budget gets an answer. Returns that key."""
    begun = time.time()
    while time.time() - begun < limit:
        key = gateway.key(1000)
        if answers(gateway, key):
            return key
        time.sleep(0.1)
    sys.exit(f"{gateway.name} didn't start\n{docker('logs', '--tail', 40, f'vs-{gateway.containers[0]}', check=False)}")


def megabytes(gateway):
    """The memory that each container's processes hold, without the file cache."""
    total = {}
    for name in gateway.containers:
        found = docker("inspect", "-f", "{{.Id}}", f"vs-{name}")
        for path in (f"/sys/fs/cgroup/system.slice/docker-{found}.scope", f"/sys/fs/cgroup/docker/{found}"):
            stat = pathlib.Path(path, "memory.stat")
            if stat.exists():
                total[name] = round(int(stat.read_text().split()[1]) / 1_000_000, 1)
    return total


class Memory(threading.Thread):
    """Samples memory while a block runs."""

    def __init__(self, gateway):
        super().__init__(daemon=True)
        self.gateway, self.peak, self.running = gateway, {}, True

    def run(self):
        while self.running:
            for name, now in megabytes(self.gateway).items():
                self.peak[name] = max(now, self.peak.get(name, 0))
            time.sleep(0.5)

    def __enter__(self):
        self.start()
        return self

    def __exit__(self, *_):
        self.running = False
        self.join()


def image_megabytes(*images):
    return sum(round(int(docker("image", "inspect", "-f", "{{.Size}}", image)) / 1_000_000) for image in images)


def test_start(gateway):
    """Seconds from nothing running, images present, to an answer for a new key with a budget."""
    took = []
    for _ in range(3):
        gateway.stop()
        begun = time.time()
        gateway.start()
        ready(gateway)
        took.append(round(time.time() - begun, 1))
    time.sleep(5)
    return {"seconds": statistics.median(took), "runs": took, "idle_megabytes": megabytes(gateway)}


def test_speed(gateway, key):
    results = {}
    direct = "http://provider:9000/v1/chat/completions"
    for name, options in {
        "one client": {"clients": 1, "delay": 0},
        "100 clients, 100 ms answers": {"clients": 100, "delay": 100},
        "100 clients, 100 ms streams": {"clients": 100, "delay": 100, "stream": True},
        "most requests": {"clients": 200, "delay": 0},
        "500 clients, 500 ms answers": {"clients": 500, "delay": 500},
    }.items():
        reset(options.pop("delay"))
        options |= {"seconds": 23, "warmup": 3, "max_tokens": 100}
        base = load(url=direct, **options)
        with Memory(gateway) as memory:
            found = load(url=gateway.url, key=key, **options)
        added = {
            at: found["total_ms"][at] and round(found["total_ms"][at] - base["total_ms"][at], 2)
            for at in ("p50", "p95", "p99")
        }
        results[name] = {
            "requests_per_second": round(found["requests_per_second"]), "added_ms": added,
            "statuses": found["statuses"], "peak_megabytes": memory.peak,
            "direct_requests_per_second": round(base["requests_per_second"]),
        }
        show(gateway, name, results[name])
    return results


def test_budget(gateway):
    results = {}
    options = {"seconds": 90, "max_tokens": 500, "until_refused": 15}
    cases = [
        (f"{clients} clients{', streaming' if stream else ''}", {"clients": clients, "stream": stream}, None)
        for clients in (50, 500) for stream in (False, True)
    ]
    cases += [
        ("50 clients that hang up", {"clients": 50, "stream": True, "abandon_after_ms": 250}, None),
        ("50 clients, gateway killed", {"clients": 50}, "kill"),
        ("50 clients, gateway restarted", {"clients": 50}, "stop"),
        ("500 clients, gateway killed", {"clients": 500}, "kill"),
    ]
    for name, extra, crash in cases:
        # Enough for about 1,000 requests, or 300 where the clients are few.
        dollars = 2 if extra["clients"] == 500 else 0.6
        reset(500)
        key = gateway.key(dollars)
        if crash:
            # Stopped partway through the budget, with requests in flight.
            worker = threading.Thread(target=load, kwargs={"url": gateway.url, "key": key, **options, **extra, "seconds": 2})
            worker.start()
            time.sleep(1.8)
            docker(*(["kill", "-s", "KILL"] if crash == "kill" else ["stop", "-t", "30"]), f"vs-{gateway.containers[0]}")
            worker.join()
            before = billed()
            docker("start", f"vs-{gateway.containers[0]}")
            ready(gateway)
            # Making sure it's ready was billed too, and has nothing to do with this key.
            reset(500)
        found = load(url=gateway.url, key=key, **options, **extra)
        total = billed() + (before if crash else 0)
        budget = round(dollars * 1_000_000)
        results[name] = {
            "budget": dollars, "billed": total / 1_000_000,
            "over_percent": round(max(0, total - budget) / budget * 100, 1),
            "unused_percent": round(max(0, budget - total) / budget * 100, 1),
            "statuses": found["statuses"],
        }
        if "abandon_after_ms" in extra:
            results[name]["recorded"] = round(gateway.recorded(key), 6)
        show(gateway, name, results[name])
    return results


def show(gateway, name, result):
    print(f"{gateway.name:9} {name}: {json.dumps(result)}", file=sys.stderr, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--only", choices=["relayorb", "cluster", "litellm"])
    parser.add_argument("--part", choices=["start", "speed", "budget"], action="append")
    parser.add_argument("--out", type=pathlib.Path)
    args = parser.parse_args()
    parts = args.part or ["start", "speed", "budget"]
    for target in ("bench", "relayorb"):
        docker("build", "-q", "-t", f"vs-{target}", "--target", target, "-f", HERE / "Dockerfile", ROOT)
    docker("network", "create", NETWORK, check=False)
    remove("provider", "helper")
    start("provider", "vs-bench", "provider")
    start("helper", "python:3.13-alpine", "sleep", "infinity")
    results = {"date": time.strftime("%Y-%m-%d"), "litellm_image": LITELLM}
    results["cpu"] = next(line.split(":")[1].strip() for line in open("/proc/cpuinfo") if line.startswith("model name"))
    try:
        for gateway in (Relayorb(), Cluster(), Litellm()):
            if args.only and gateway.name != args.only:
                continue
            found = results[gateway.name] = {}
            images = {
                "relayorb": ["vs-relayorb"],
                "cluster": ["vs-relayorb", "postgres:16-alpine"],
                "litellm": [LITELLM, "postgres:16-alpine", "redis:7-alpine"],
            }[gateway.name]
            try:
                if "start" in parts:
                    found["start"] = test_start(gateway) | {"image_megabytes": image_megabytes(*images)}
                    show(gateway, "start", found["start"])
                else:
                    gateway.stop()
                    gateway.start()
                key = ready(gateway)
                if "speed" in parts:
                    found["speed"] = test_speed(gateway, key)
                if "budget" in parts:
                    found["budget"] = test_budget(gateway)
            finally:
                gateway.stop()
    finally:
        remove("provider", "helper")
        docker("network", "rm", NETWORK, check=False)
    text = json.dumps(results, indent=2)
    if args.out:
        args.out.write_text(text + "\n")
    print(text)


if __name__ == "__main__":
    main()

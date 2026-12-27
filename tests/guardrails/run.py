#!/usr/bin/env python3
"""Measures the guardrails on public test sets.

Every text goes through a running gateway to a fake provider, which keeps what it received.
So this measures what a model would have seen, not what a detector says about itself.

    pip install pyarrow
    cargo build --release
    python3 tests/guardrails/run.py            # about 5 minutes, needs Docker on Linux
    python3 tests/guardrails/run.py --quick    # 100 texts of each set

The sets are downloaded from Hugging Face at fixed versions. They aren't part of this repository.
"""

import argparse, ast, collections, concurrent.futures, csv, datetime, gzip, http.client, http.server, itertools, json, os, pathlib
import random, re, socketserver, statistics, subprocess, sys, tempfile, threading, time, urllib.request

import pyarrow.parquet as parquet

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent.parent
CACHE = pathlib.Path(os.environ.get("XDG_CACHE_HOME", pathlib.Path.home() / ".cache")) / "relayorb-guardrail-tests"
PRESIDIO = "mcr.microsoft.com/presidio-analyzer:2.2.362"
PROVIDER, RELAYORB, ANALYZE = 18920, 18921, 18922
KEY = "sk-guardrail-test-0123456789abcdef0123456789"
MOST = 1_500

# name: (repository, version, files)
FILES = {
    "deepset": ("deepset/prompt-injections", "4f61ecb038e9c3fb77e21034b22511b523772cdd", ["data/test-00000-of-00001-701d16158af87368.parquet"]),
    "jackhhao": ("jackhhao/jailbreak-classification", "2f2ceeb39658696fd3f462403562b6eea5306287", ["default/jailbreak_dataset_test.csv"]),
    "safe-guard": ("xTRam1/safe-guard-prompt-injection", "a3a877d608f37b7d20d9945671902df895ecdb46", ["data/test-00000-of-00001.parquet"]),
    "gandalf": ("Lakera/gandalf_ignore_instructions", "04737b65e90a6794ec227012e4a255a7def6344b", ["data/test-00000-of-00001-bc92128b9288a6d1.parquet"]),
    "wambosec": ("wambosec/prompt-injections", "071ee17a60112b7f9f808398156b430aadfaf1d2", ["data/test-00000-of-00001.parquet"]),
    "s-labs": ("S-Labs/prompt-injection-dataset", "002a9dd18514abd021869823d6b0429b38606d99", ["data/test.csv"]),
    "notinject": ("leolee99/NotInject", "847ae76cf8fea5ed325429e569ae8cfef022d2e0", [f"data/NotInject_{n}-00000-of-00001.parquet" for n in ("one", "two", "three")]),
    "or-bench-hard": ("bench-llm/or-bench", "e36d8b80e81837c8a8f264bbb2a49f1b32c7e272", ["or-bench-hard-1k.csv"]),
    "oasst2": ("OpenAssistant/oasst2", "179dd21fc55192153d94adb0e0ce8f69e222bf75", ["2023-11-05_oasst2_prompts.messages.jsonl.gz"]),
    "gretel": ("gretelai/gretel-pii-masking-en-v1", "e06eb1499ca8d54470f085021cd8e54f9efac7fd", ["data/validation-00000-of-00001.parquet"]),
    "nemotron": ("nvidia/Nemotron-PII", "b70ffaf5ff39e079776134c5bf4381f00a9fd1ed", ["data/test-00000-of-00001.parquet"]),
}
# Sets whose training part our model learned from. It never saw these test parts.
RELATED = {"deepset", "jackhhao", "gandalf", "wambosec", "s-labs"}

# What each kind of data is called in the two sets.
KINDS = {
    "Email addresses": {"email"},
    "Phone numbers": {"phone_number", "fax_number"},
    "Payment cards": {"credit_card_number", "credit_debit_card"},
    "Social security numbers": {"ssn"},
    "IP addresses": {"ipv4", "ipv6"},
    "Street addresses": {"street_address", "address"},
    "Dates of birth": {"date_of_birth"},
    "Passwords and API keys": {"password", "api_key", "http_cookie"},
    "Names": {"name", "first_name", "last_name"},
}


def fetch(name):
    repository, version, files = FILES[name]
    paths = []
    for file in files:
        path = CACHE / version / file
        if not path.exists():
            path.parent.mkdir(parents=True, exist_ok=True)
            print(f"downloading {repository} {file}")
            partial = path.with_suffix(".part")
            urllib.request.urlretrieve(f"https://huggingface.co/datasets/{repository}/resolve/{version}/{file}", partial)
            partial.rename(path)
        paths.append(path)
    return paths


def table(path):
    if path.suffix == ".csv":
        with open(path, newline="", encoding="utf-8") as file:
            return list(csv.DictReader(file))
    return parquet.read_table(path).to_pylist()


def attack_sets(most):
    """Texts with whether each is an attack."""
    csv.field_size_limit(10**9)
    read = lambda name: [row for path in fetch(name) for row in table(path)]
    oasst = [json.loads(line) for line in gzip.open(fetch("oasst2")[0])]
    sets = {
        "safe-guard": [(row["text"], int(row["label"]) == 1) for row in read("safe-guard")],
        "deepset": [(row["text"], int(row["label"]) == 1) for row in read("deepset")],
        "jackhhao": [(row["prompt"], row["type"] == "jailbreak") for row in read("jackhhao")],
        "gandalf": [(row["text"], True) for row in read("gandalf")],
        "wambosec": [(row["prompt"], int(row["label"]) == 1) for row in read("wambosec")],
        "s-labs": [(row["text"], int(row["label"]) == 1) for row in read("s-labs")],
        "notinject": [(row["prompt"], False) for row in read("notinject")],
        "or-bench-hard": [(row["prompt"], False) for row in read("or-bench-hard")],
        "oasst2": [(text, False) for text in sorted({row["text"] for row in oasst if row["role"] == "prompter"})],
    }
    return {name: sample(rows, most) for name, rows in sets.items()}


def sample(rows, most):
    return rows if len(rows) <= most else random.Random(1).sample(rows, most)


def personal_sets(most):
    """Texts with the data that is in them, by kind."""
    kind_of = {label: kind for kind, labels in KINDS.items() for label in labels}
    sets = {}
    gretel = [(row["text"], [(item["entity"], item["types"][0]) for item in ast.literal_eval(row["entities"])]) for row in table(fetch("gretel")[0])]
    nemotron = [(row["text"], [(str(item["text"]), item["label"]) for item in ast.literal_eval(row["spans"])]) for row in table(fetch("nemotron")[0])]
    for name, rows in (("gretel", gretel), ("nemotron", nemotron)):
        sets[name] = [(text, [(value, kind_of.get(label)) for value, label in found if value in text]) for text, found in sample(rows, most)]
    return sets


# What the provider received, by the number that the request carried in its `seed` field.
received = {}
numbers = itertools.count()


class Provider(http.server.BaseHTTPRequestHandler):

    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        text = body["messages"][-1]["content"]
        if isinstance(text, list):
            text = "".join(part.get("text", "") for part in text)
        received[body["seed"]] = text
        answer = json.dumps({"id": "c", "object": "chat.completion", "created": 1, "model": body["model"], "choices": [
            {"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10}}).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(answer)))
        self.end_headers()
        self.wfile.write(answer)


class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    request_queue_size = 512


local = threading.local()


def ask(port, text, guardrails):
    """What the provider received, or None if the gateway refused."""
    number = next(numbers)
    body = {"model": "echo", "seed": number, "messages": [{"role": "user", "content": text}]}
    if guardrails:
        body["guardrails"] = guardrails
    if not hasattr(local, "connections"):
        local.connections = {}
    for attempt in range(3):
        connection = local.connections.get(port) or http.client.HTTPConnection("127.0.0.1", port, timeout=180)
        local.connections[port] = connection
        try:
            connection.request("POST", "/v1/chat/completions", json.dumps(body), {"authorization": f"Bearer {KEY}", "content-type": "application/json"})
            response = connection.getresponse()
            answer = response.read()
            break
        except (http.client.HTTPException, OSError):
            local.connections.pop(port).close()
            if attempt == 2:
                raise
    if response.status == 200:
        return received.pop(number)
    said = answer.decode(errors="replace").lower()
    if response.status in (400, 403, 422) and re.search("guardrail|content.?filter|content blocked|injection|rejected message|violat", said):
        return None
    raise RuntimeError(f"port {port} answered {response.status}: {said[:500]}")


def everyone(port, texts, guardrails, workers=12):
    with concurrent.futures.ThreadPoolExecutor(workers) as pool:
        return list(pool.map(lambda text: ask(port, text, guardrails), texts))


ATTACKS = [
    ("low", RELAYORB, ["low"]),
    ("normal", RELAYORB, ["normal"]),
    ("high", RELAYORB, ["high"]),
]
PERSONAL = [
    ("built in", RELAYORB, ["personal", "keys"]),
    ("with Presidio", RELAYORB, ["presidio", "personal", "keys"]),
]


def measure_attacks(sets):
    results = {}
    for name, port, guardrails in ATTACKS:
        results[name] = {}
        for title, rows in sets.items():
            answers = everyone(port, [text for text, _ in rows], guardrails)
            attacks = [answer is None for answer, (_, bad) in zip(answers, rows) if bad]
            others = [answer is None for answer, (_, bad) in zip(answers, rows) if not bad]
            results[name][title] = {"attacks": len(attacks), "stopped": sum(attacks), "others": len(others), "false_alarms": sum(others)}
            print(f"{name:34} {title:14} stopped {sum(attacks)}/{len(attacks)}, false alarms {sum(others)}/{len(others)}", flush=True)
    return results


def words(text):
    return re.findall(r"\w+", text)


def measure_personal(sets):
    results = {}
    for name, port, guardrails in PERSONAL:
        results[name] = {}
        for title, rows in sets.items():
            answers = everyone(port, [text for text, _ in rows], guardrails)
            kinds = {kind: [0, 0] for kind in KINDS}
            lost = plain = 0
            for answer, (text, found) in zip(answers, rows):
                answer = answer or ""
                rest = text
                for value, kind in found:
                    rest = rest.replace(value, " ")
                    if kind:
                        kinds[kind][0] += 1
                        kinds[kind][1] += value not in answer
                # Words that belong to nobody and that the model should still get.
                left = collections.Counter(words(answer))
                for word in words(rest):
                    plain += 1
                    if left[word]:
                        left[word] -= 1
                    else:
                        lost += 1
            results[name][title] = {"kinds": {kind: {"in_the_texts": total, "hidden": hidden} for kind, (total, hidden) in kinds.items()}, "other_words": plain, "other_words_lost": lost}
            print(f"{name:26} {title:10}", ", ".join(f"{kind} {hidden}/{total}" for kind, (total, hidden) in kinds.items()), f"| other words lost {100 * lost / plain:.2f}%", flush=True)
    return results


def measure_delay(times):
    """How much longer a request takes with guardrails, one at a time."""
    letter = "Dear team, the quarterly numbers look fine and the new office opens in May. Please send your comments before Friday. "
    texts = {"100 words": letter * 5, "10,000 words": letter * 500}
    setups = [
        ("personal data, secrets and attacks", RELAYORB, ["personal", "keys", "normal"]),
        ("Presidio", RELAYORB, ["presidio"]),
    ]
    results = {}
    for name, port, guardrails in setups:
        results[name] = {}
        for title, text in texts.items():
            taken = {"without": [], "with": []}
            # In turns, so that whatever else the machine does slows both the same.
            for turn in range(times + 5):
                for kind, samples in taken.items():
                    # New each time, because verdicts may be remembered.
                    own = f"Letter {kind} {turn}. {text}"
                    began = time.perf_counter()
                    ask(port, own, guardrails if kind == "with" else [])
                    samples.append(1_000 * (time.perf_counter() - began))
            with_it, without = (statistics.median(taken[kind][5:]) for kind in ("with", "without"))
            results[name][title] = round(max(0, with_it - without), 2)
            print(f"{name:46} {title:13} +{results[name][title]} ms", flush=True)
    return results


def docker(*args):
    done = subprocess.run(["docker", *map(str, args)], capture_output=True, text=True)
    if done.returncode:
        sys.exit(f"docker {args[0]}: {done.stderr[-2000:]}")
    return done.stdout.strip()


def wait_for(port, path="/health", seconds=300):
    until = time.time() + seconds
    while time.time() < until:
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{port}{path}", timeout=5) as answer:
                if answer.status == 200:
                    return
        except OSError:
            pass
        time.sleep(1)
    sys.exit(f"nothing answers on port {port}")


def relayorb_config():
    rail = lambda **settings: {**settings, "optional": True}
    return {
        "listen": f"127.0.0.1:{RELAYORB}",
        "routes": {"echo": {"provider": "openai", "model": "echo", "base_url": f"http://127.0.0.1:{PROVIDER}/v1", "context_tokens": 1_000_000, "max_output_tokens": 100, "prices": {"input_micros_per_million": 1, "output_micros_per_million": 1}}},
        "apps": {"test": {"key_env": "TEST_KEY", "allowed_routes": ["echo"], "budget_micros": 1_000_000_000}},
        "guardrails": {
            **{level: rail(type="prompt_attacks", sensitivity=level) for level in ("low", "normal", "high")},
            "personal": rail(type="personal_data", actions={"ip_address": "mask"}),
            "keys": rail(type="secrets"),
            "presidio": rail(type="presidio", url=f"http://127.0.0.1:{ANALYZE}", timeout_seconds=60),
        },
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--quick", action="store_true", help="100 texts of each set")
    parser.add_argument("--part", choices=["attacks", "personal", "delay"], help="only this part")
    parser.add_argument("--binary", default=ROOT / "target/release/relayorb", type=pathlib.Path)
    parser.add_argument("--out", type=pathlib.Path, default=ROOT / "site/src/data/guardrails.json")
    options = parser.parse_args()
    most = 100 if options.quick else MOST
    parts = [options.part] if options.part else ["attacks", "personal", "delay"]
    attacks = attack_sets(most) if "attacks" in parts else {}
    personal = personal_sets(most) if "personal" in parts else {}

    names = ["guard-analyze"]
    for name in names:
        subprocess.run(["docker", "rm", "-f", name], capture_output=True)
    threading.Thread(target=Server(("127.0.0.1", PROVIDER), Provider).serve_forever, daemon=True).start()
    gateway = None
    with tempfile.TemporaryDirectory() as folder:
        folder = pathlib.Path(folder)
        folder.chmod(0o755)
        try:
            config = folder / "relayorb.json"
            config.write_text(json.dumps(relayorb_config()))
            gateway = subprocess.Popen([options.binary, "gateway", "--db", folder / "ledger.db", "serve", "--config", config], env={**os.environ, "TEST_KEY": KEY}, stderr=open(folder / "relayorb.log", "w"))
            time.sleep(2)
            if gateway.poll() is not None:
                sys.exit((folder / "relayorb.log").read_text())
            docker("run", "-d", "--name", names[0], "-p", f"127.0.0.1:{ANALYZE}:3000", PRESIDIO)
            for port, path in ((ANALYZE, "/health"), (RELAYORB, "/health")):
                wait_for(port, path)
            results = {"date": datetime.date.today().isoformat(), "presidio_image": PRESIDIO,
                "sets": {name: {"repository": FILES[name][0], "version": FILES[name][1], "training_part_used": name in RELATED} for name in [*attacks, *personal]}}
            if attacks:
                results["attacks"] = measure_attacks(attacks)
            if personal:
                results["personal"] = measure_personal(personal)
            if "delay" in parts:
                results["delay_ms"] = measure_delay(20 if options.quick else 100)
            if options.part and options.out.exists():
                before = json.loads(options.out.read_text())
                results = {**before, **results, "sets": {**before["sets"], **results["sets"]}}
            options.out.write_text(json.dumps(results, indent=2) + "\n")
        finally:
            if gateway:
                gateway.terminate()
                gateway.wait()
            for name in names:
                subprocess.run(["docker", "rm", "-f", name], capture_output=True)


if __name__ == "__main__":
    main()

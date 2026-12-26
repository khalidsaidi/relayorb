"""Shared paths and helpers for the plugin tests."""

import json
import os
import shutil
import socket
from pathlib import Path

PLUGIN = Path(__file__).resolve().parent.parent
SKILL = PLUGIN / "skills" / "budget-llm-calls"
EXAMPLE = SKILL / "assets" / "relayorb.example.json"
SIZE_BUDGET = SKILL / "scripts" / "size_budget.py"
VERIFY_GATEWAY = SKILL / "scripts" / "verify_gateway.sh"
MCP_SERVER = Path(__file__).resolve().parent / "fixtures" / "notes_mcp_server.py"


def relayorb():
    """Path of the RelayOrb CLI, or None when it is not installed."""
    return shutil.which(os.environ.get("RELAYORB_BIN", "relayorb"))


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def example_config():
    return json.loads(EXAMPLE.read_text(encoding="utf-8"))


def priced_config():
    """The example with prices set by hand, so price list updates don't change results."""
    config = example_config()
    config["routes"]["openai"].update(
        context_tokens=1_050_000,
        prices={
            "input_micros_per_million": 100_000,
            "output_micros_per_million": 500_000,
            "cache_read_micros_per_million": 10_000,
            "cache_write_micros_per_million": 125_000,
            "long_context": {
                "above_input_tokens": 272_000,
                "input_micros_per_million": 200_000,
                "output_micros_per_million": 750_000,
                "cache_read_micros_per_million": 20_000,
                "cache_write_micros_per_million": 250_000,
            },
        },
    )
    config["routes"]["claude"].update(
        context_tokens=1_000_000,
        prices={
            "input_micros_per_million": 2_000_000,
            "output_micros_per_million": 10_000_000,
            "cache_read_micros_per_million": 100_000,
            "cache_write_micros_per_million": 2_500_000,
        },
    )
    return config


def write_json(path, value):
    Path(path).write_text(json.dumps(value, indent=2), encoding="utf-8")
    return str(path)

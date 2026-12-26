#!/usr/bin/env python3
"""Size RelayOrb app budgets against real concurrency.

Reads a RelayOrb gateway config and computes, with the gateway's own formula,
how much each route holds per in-flight request and the smallest app budget
that admits a given number of concurrent requests.

Standard library only. No network access. Reads the config and, optionally,
the output of `relayorb gateway prices --json` and `relayorb gateway usage
--json`; writes nothing.

Exit status: 0 every app fits, 1 at least one app budget is too small,
2 the config could not be read or sized.
"""

import argparse
import json
import sys

MILLION = 1_000_000


class ConfigError(Exception):
    pass


REQUEST_ALLOWANCE = 2_048
SEARCH_RESULT_TOKENS = 20_000


def _rate_table(prices):
    """Highest input rate and the output rate, with the gateway's default cache rates."""
    base = prices["input_micros_per_million"]
    write = prices.get("cache_write_micros_per_million")
    if write is None:
        write = (base * 5 + 3) // 4
    read = prices.get("cache_read_micros_per_million")
    return max(base, read or 0, write), prices["output_micros_per_million"]


def reserve_micros(route, prompt_bytes=None, searches=0):
    """Most USD micros one in-flight request can hold on this route.

    Mirrors Prices::reserve in crates/relayorb/src/gateway/config.rs. Without
    prompt_bytes it assumes a prompt that fills the context window. With it, each
    byte of the request body counts as a token, as in the gateway. Long-context
    rates apply once the input passes their threshold. One-hour cache writes
    cost more than this covers.
    """
    tokens = route["context_tokens"]
    if prompt_bytes is not None:
        tokens = min(tokens, prompt_bytes + REQUEST_ALLOWANCE)
    tokens = tokens * (searches + 1) + SEARCH_RESULT_TOKENS * searches * (searches + 1) // 2
    prices = route["prices"]
    tables = [_rate_table(prices)]
    long = prices.get("long_context")
    if long and tokens > long["above_input_tokens"]:
        tables.append(_rate_table(long))
    total = max(
        tokens * rate + route["max_output_tokens"] * output for rate, output in tables
    )
    fee = prices.get("web_search_micros_per_call")
    return (total + MILLION - 1) // MILLION + searches * (10_000 if fee is None else fee)


BUDGETS = {
    "budget_micros": "lifetime",
    "daily_budget_micros": "daily",
    "weekly_budget_micros": "weekly",
    "monthly_budget_micros": "monthly",
}


def _positive_int(value):
    return isinstance(value, int) and not isinstance(value, bool) and value > 0


def with_prices(config, listed):
    """The config, with the prices and limits that its routes leave out filled in."""
    routes = {}
    for name, route in (config.get("routes") or {}).items():
        found = listed.get(name)
        if found is None:
            raise ConfigError(f"route {name} is not in the --prices file; export it again")
        if "error" in found:
            raise ConfigError(f"route {name}: {found['error']}")
        fields = ("context_tokens", "max_output_tokens", "prices")
        # What the config sets wins, as in the gateway, also if it changed since the export.
        filled = {field: found[field] for field in fields if route.get(field) is None}
        routes[name] = {**route, **filled}
        if "max_output_tokens" in filled and _positive_int(routes[name]["context_tokens"]):
            limit = min(filled["max_output_tokens"], routes[name]["context_tokens"])
            routes[name]["max_output_tokens"] = limit
    return {**config, "routes": routes}


def check_route(name, route):
    if not isinstance(route, dict):
        raise ConfigError(f"route {name}: expected an object")
    if any(field not in route for field in ("context_tokens", "max_output_tokens", "prices")):
        raise ConfigError(
            f"route {name} takes prices or limits from the price list; pass --prices with "
            "the output of `relayorb gateway prices --config relayorb.json --json`"
        )
    if not isinstance(route["prices"], dict):
        raise ConfigError(f"route {name}: prices must be an object")
    for field in ("context_tokens", "max_output_tokens"):
        if not _positive_int(route.get(field)):
            raise ConfigError(
                f"route {name}: {field} is not filled in; "
                "copy it from the provider's model page"
            )
    if route["max_output_tokens"] > route["context_tokens"]:
        raise ConfigError(f"route {name}: max_output_tokens exceeds context_tokens")
    prices = route["prices"]
    for field in ("input_micros_per_million", "output_micros_per_million"):
        # Servers of your own and some OpenRouter models are free.
        free = "base_url" in route and prices.get(field) == 0
        if not free and not _positive_int(prices.get(field)):
            raise ConfigError(
                f"route {name}: {field} is not filled in; "
                "copy it from the provider's price page"
            )
    if not isinstance(prices.get("long_context") or {}, dict):
        raise ConfigError(f"route {name}: long_context must be an object")
    for field in ("cache_read_micros_per_million", "cache_write_micros_per_million"):
        value = prices.get(field)
        if value is not None and (
            not isinstance(value, int) or isinstance(value, bool) or value < 0
        ):
            raise ConfigError(f"route {name}: {field} must be a nonnegative integer")


def size(config, concurrency, usage=None, prompt_bytes=None, searches=0):
    """Return one report per app. `concurrency` maps app name to a count."""
    apps = config.get("apps")
    routes = config.get("routes")
    if not isinstance(apps, dict) or not apps or not isinstance(routes, dict) or not routes:
        raise ConfigError("the config needs at least one app and one route")
    reserves = {}
    for name, route in routes.items():
        check_route(name, route)
        reserves[name] = reserve_micros(route, prompt_bytes, searches)
    usage = usage or {}
    reports = []
    for name, app in apps.items():
        limits = {
            field: app[field]
            for field in BUDGETS
            if isinstance(app, dict) and app.get(field) is not None
        }
        allowed = app.get("allowed_routes") if isinstance(app, dict) else None
        if not limits or not all(_positive_int(limit) for limit in limits.values()):
            raise ConfigError(
                f"app {name}: set budget_micros, daily_budget_micros, "
                "weekly_budget_micros or monthly_budget_micros to a positive integer"
            )
        if not isinstance(allowed, list) or not allowed:
            raise ConfigError(f"app {name}: allowed_routes must list at least one route")
        # A name may end in * to allow every route that starts the same.
        allowed = [
            route
            for name_or_start in allowed
            for route in (
                [route for route in reserves if route.startswith(name_or_start[:-1])]
                if str(name_or_start).endswith("*")
                else [name_or_start]
            )
        ]
        if not allowed:
            raise ConfigError(f"app {name}: no route matches its allowed_routes")
        unknown = [route for route in allowed if route not in reserves]
        if unknown:
            raise ConfigError(f"app {name}: unknown route {unknown[0]}")
        worst_route = max(allowed, key=lambda route: reserves[route])
        worst = reserves[worst_route]
        used = usage.get(name, {})
        spending = {
            "budget_micros": used.get("spent_micros", 0),
            "daily_budget_micros": used.get("spent_today_micros", 0),
            "weekly_budget_micros": used.get("spent_this_week_micros", 0),
            "monthly_budget_micros": used.get("spent_this_month_micros", 0),
        }
        # The budget with the least left is the one that refuses requests.
        field = min(limits, key=lambda field: limits[field] - spending[field])
        budget, spent = limits[field], spending[field]
        held = used.get("reserved_micros", 0)
        wanted = concurrency.get(name, concurrency.get(None, 1))
        required = spent + held + wanted * worst
        free = budget - spent - held
        reports.append(
            {
                "app": name,
                "period": BUDGETS[field],
                "budget_micros": budget,
                "spent_micros": spent,
                "held_micros": held,
                "routes": {route: reserves[route] for route in allowed},
                "worst_route": worst_route,
                "worst_reserve_micros": worst,
                "max_concurrent_now": max(free, 0) // worst if worst else None,
                "concurrency": wanted,
                "required_budget_micros": required,
                "shortfall_micros": max(required - budget, 0),
                "spend_headroom_micros": max(budget - required, 0),
                "fits": required <= budget,
            }
        )
    return reports


def usd(micros):
    return f"${micros / MILLION:.6f}"


def render(reports):
    lines = []
    for report in reports:
        lines.append(
            f"app {report['app']}: {report['period']} budget {report['budget_micros']} micros "
            f"({usd(report['budget_micros'])}), spent {report['spent_micros']}, "
            f"held {report['held_micros']}"
        )
        for route, held in report["routes"].items():
            lines.append(
                f"  route {route}: holds up to {held} micros ({usd(held)}) per in-flight request"
            )
        most = report["max_concurrent_now"]
        lines.append(
            f"  admits {'any number of' if most is None else most} concurrent request(s) on "
            f"its most expensive route ({report['worst_route']})"
        )
        verdict = (
            f"OK, {report['spend_headroom_micros']} micros can be spent before "
            "this concurrency is denied"
            if report["fits"]
            else f"TOO SMALL by {report['shortfall_micros']} micros"
        )
        lines.append(
            f"  concurrency {report['concurrency']} needs a budget of at least "
            f"{report['required_budget_micros']} micros "
            f"({usd(report['required_budget_micros'])}): {verdict}"
        )
    return "\n".join(lines)


def parse_concurrency(default, overrides):
    result = {None: default}
    for item in overrides:
        name, separator, count = item.rpartition("=")
        if not separator or not name or not count.isdigit() or int(count) < 1:
            raise ConfigError(f"--app expects NAME=COUNT with COUNT >= 1, got {item!r}")
        result[name] = int(count)
    return result


def load_usage(path):
    with open(path, encoding="utf-8") as handle:
        data = json.load(handle)
    return {row["app"]: row for row in data.get("apps", [])}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("config", help="path to relayorb.json")
    parser.add_argument(
        "--concurrency",
        type=int,
        default=1,
        help="requests each app can have in flight at once (default 1)",
    )
    parser.add_argument(
        "--app",
        action="append",
        default=[],
        metavar="NAME=COUNT",
        help="concurrency for one app; repeatable; overrides --concurrency",
    )
    parser.add_argument(
        "--prices",
        metavar="FILE",
        help="output of `relayorb gateway prices --json`; needed when a route "
        "leaves its prices or limits to the price list",
    )
    parser.add_argument(
        "--usage",
        metavar="FILE",
        help="output of `relayorb gateway usage --json`, to count what the "
        "ledger has already spent and still holds",
    )
    parser.add_argument(
        "--prompt-bytes",
        type=int,
        help="size of the largest request body the code sends; without it, "
        "every prompt is assumed to fill the context window",
    )
    parser.add_argument(
        "--searches",
        type=int,
        default=0,
        help="hosted web searches one request may run (default 0)",
    )
    parser.add_argument("--json", action="store_true", help="print JSON")
    args = parser.parse_args(argv)
    try:
        if args.concurrency < 1:
            raise ConfigError("--concurrency must be at least 1")
        if (args.prompt_bytes or 0) < 0 or args.searches < 0:
            raise ConfigError("--prompt-bytes and --searches cannot be negative")
        with open(args.config, encoding="utf-8") as handle:
            config = json.load(handle)
        if not isinstance(config, dict):
            raise ConfigError("the config must be a JSON object")
        concurrency = parse_concurrency(args.concurrency, args.app)
        unknown = [name for name in concurrency if name and name not in config.get("apps", {})]
        if unknown:
            raise ConfigError(f"--app names an app that is not in the config: {unknown[0]}")
        if args.prices:
            with open(args.prices, encoding="utf-8") as handle:
                config = with_prices(config, json.load(handle)["routes"])
        usage = load_usage(args.usage) if args.usage else None
        reports = size(config, concurrency, usage, args.prompt_bytes, args.searches)
    except (OSError, ValueError, KeyError, TypeError, ConfigError) as error:
        print(f"size_budget: {error}", file=sys.stderr)
        return 2
    print(json.dumps(reports, indent=2) if args.json else render(reports))
    return 0 if all(report["fits"] for report in reports) else 1


if __name__ == "__main__":
    sys.exit(main())

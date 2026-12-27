"""Real yt-dlp option consumption oracle. No downloads or option actions run.

Only Option.process is replaced to observe identity without executing callbacks,
reading credentials/configuration, or validating arbitrary fixture values.
The installed parser still owns token consumption, clusters and abbreviations.
"""
import json
import optparse
import runpy
from pathlib import Path

from yt_dlp.options import create_parser
from yt_dlp.version import __version__

ROOT = Path(__file__).resolve().parents[1]


def corpus():
    worker = runpy.run_path(str(ROOT / "worker/ytdlp_worker.py"), run_name="oracle_worker")
    schema = worker["argument_schema"]()
    cases = [[], ["-o", "--", "--exec", "audit-marker"], ["--", "--exec", "-U"],
             ["-oURL.%(ext)s"], ["-uUser", "--password", "dummy"], ["--netrc"],
             ["-Uv"], ["-vU"], ["--unknown"], ["--u"], ["-o"], ["--netrc=value"],
             ["--replace-in-metadata", "title", "--", "-U", "--netrc"]]
    for option in schema["options"]:
        if option["dynamic"]:
            continue
        values = ["--"] * option["nargs"]
        for name in option["names"]:
            cases.extend([[name, *values], ["url", name, *values, "--netrc"],
                          ["--", name, *values], ["-o", name, "--netrc"]])
            if name.startswith("--"):
                # All prefixes exercise collisions and same-option aliases.
                cases.extend([[name[:length], *values] for length in range(3, len(name))])
                cases.append([f"{name}=Uvalue", *values[1:], "--netrc"])
            else:
                cases.append([f"-v{name[1:]}Uvalue", *values[1:], "--netrc"])
    cases = sorted({tuple(args) for args in cases})
    results = []
    for args in cases:
        parser = create_parser()
        options = []
        dynamic = set()
        for definition in schema["options"]:
            if definition["dynamic"]:
                dynamic.update(definition["names"])
        def observe(name, value, values, parser):
            if name in dynamic:
                raise optparse.OptParseError("dynamic option")
            options.append(name)
        for option in {*parser._short_opt.values(), *parser._long_opt.values()}:
            option.process = observe
        try:
            parser.parse_args(list(args))
        except optparse.OptParseError:
            results.append({"args": args, "valid": False, "options": []})
        else:
            results.append({"args": args, "valid": True, "options": options})
    return {"yt_dlp_version": __version__, "schema": schema, "cases": results}


if __name__ == "__main__":
    print(json.dumps(corpus()))

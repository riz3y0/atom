#!/usr/bin/env python3
"""Rebuild src/models.tsv, the model facts atom ships with, from models.dev.

    python3 scripts/models.py

Columns: id, prompt window, max output, then USD per million tokens for input,
cache read, cache write and output, knowledge cutoff, release date, and flags
(r = reasons, v = sees images). An empty column means models.dev doesn't say.
"""

import json
import pathlib
import re
import urllib.request

# The first provider that lists a model wins, so its maker comes before resellers.
PROVIDERS = """anthropic openai google xai deepseek alibaba moonshotai zai zhipuai mistral minimax
cohere xiaomi stepfun inception meta nvidia groq ollama-cloud amazon-bedrock""".split()

REGION = re.compile(r"^(us-gov|us|eu|ca|in|au|jp|apac|apne|global)\.")
VENDOR = re.compile(r"^(anthropic|openai|amazon|meta|mistral|deepseek|qwen|zai|minimax|nvidia|google|moonshotai|moonshot|cohere|writer)\.")
BEDROCK_VERSION = re.compile(r"-v?\d+:\d+$")


def key(model_id):
    """The spelling `canon` in src/models.rs reduces an id to."""
    name = model_id.lower().split("/")[-1]
    name = VENDOR.sub("", REGION.sub("", name))
    return re.sub(r"[.:_]", "-", BEDROCK_VERSION.sub("", name))


def main():
    request = urllib.request.Request("https://models.dev/api.json", headers={"User-Agent": "atom"})
    providers = json.load(urllib.request.urlopen(request, timeout=60))
    rows = {}
    for provider in PROVIDERS:
        for model in providers[provider]["models"].values():
            name, limit, cost = key(model["id"]), model["limit"], model.get("cost") or {}
            window = limit.get("input") or limit.get("context")
            # `v3-2` is how Bedrock names DeepSeek V3.2: too short to mean anything here.
            if not (model.get("tool_call") and window and limit.get("output")) or re.match(r"v\d", name) or name.endswith("-healthcare"):
                continue
            # How much of an open model's window Bedrock serves says nothing about other hosts.
            if provider == "amazon-bedrock" and not re.search(r"(^|\.)(amazon|anthropic)\.", model["id"]):
                continue
            # Bedrock's prices carry a regional surcharge: no price beats a wrong one.
            priced = provider != "amazon-bedrock" and cost.get("input") and cost.get("output")
            prices = [cost.get(k, "") if priced else "" for k in ("input", "cache_read", "cache_write", "output")]
            flags = "r" * bool(model.get("reasoning")) + "v" * ("image" in model.get("modalities", {}).get("input", []))
            rows.setdefault(name, [name, window, limit["output"], *prices, model.get("knowledge") or "", model.get("release_date") or "", flags])
    out = pathlib.Path(__file__).resolve().parent.parent / "src" / "models.tsv"
    out.write_text("".join("\t".join(map(str, rows[k])) + "\n" for k in sorted(rows)))
    print(f"{len(rows)} models -> {out}")


if __name__ == "__main__":
    main()

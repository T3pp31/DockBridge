#!/usr/bin/env python3
"""Small workflow parsing helpers shared by offline CI guard tests."""
import re


def jobs(text):
    body = text[text.index("\njobs:\n") + len("\njobs:\n"):]
    parts = re.split(r"(?m)^  ([A-Za-z0-9_-]+):\n", body)
    return {parts[i]: parts[i + 1] for i in range(1, len(parts), 2)}


def step(job_text, name, indent="      "):
    match = re.search(
        rf"(?ms)^{indent}- name: {re.escape(name)}\n.*?(?=^{indent}- name: |\Z)", job_text
    )
    if match is None:
        raise AssertionError(f"step {name!r} not found")
    return match.group(0).rstrip()

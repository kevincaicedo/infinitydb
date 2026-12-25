"""Copies a nextest run's output and names its red tests in one annotation.

  cargo nextest run ... 2>&1 | python3 -I scripts/name_reds.py

A public run's log asks for a sign-in; its annotations do not. The last line written is
one `::error` command with each test that ended red and the line it panicked at, since a
step shows ten annotations at most and an annotation holds 64 KiB. A run with no red test
is copied and nothing is added. The exit is 0: the run's own stands through `pipefail`.
"""
import re
import sys

COLOUR = re.compile(r"\x1b\[[0-9;]*m")
# nextest's status of a test that did not pass, its time, its place in the run, its name.
RED = re.compile(
    r"\s+(FAIL|TIMEOUT|LEAK-FAIL|ABORT|SIG[A-Z0-9]+|XFAIL) \[[^]]*\] (?:\([^)]*\) )?(\S+ \S+)")
PANIC = re.compile(r"\s*thread '([^']+)' .*panicked at (\S+?):?$")
LIMIT = 60_000


def main():
    reds, panics = {}, {}
    for raw in sys.stdin.buffer:
        sys.stdout.buffer.write(raw)
        sys.stdout.buffer.flush()
        line = COLOUR.sub("", raw.decode("utf-8", "replace")).rstrip()
        if red := RED.fullmatch(line):
            reds[red[2]] = red[1]
        elif panic := PANIC.fullmatch(line):
            panics.setdefault(panic[1], panic[2])
    if not reds:
        return
    rows = []
    for name, word in sorted(reds.items()):
        at = panics.get(name.split(" ", 1)[1])
        rows.append(f"{word} {name}" + (f" at {at}" if at else ""))
    text = "\n".join(rows)[:LIMIT].replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")
    print(f"::error title=red tests: {len(rows)}::{text}", flush=True)


main()

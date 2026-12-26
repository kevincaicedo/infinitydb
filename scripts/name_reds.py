"""Copies a nextest run's output and names its red tests in annotations.

  cargo nextest run ... 2>&1 | python3 -I scripts/name_reds.py

A public run's log asks for a sign-in; its annotations do not. The last lines written are
`::error` commands with each test that ended red and the line it panicked at. GitHub's runner
cuts a message at 4096 characters and keeps ten errors a step, its own line on the exit code
among them, so the script writes nine at most and the last says how many reds it leaves out.
The first three are the first three reds, each named as it ends: a job that meets its time limit
is stopped before the list.
A run that ends before its first test, at a build or a test binary that does not start, has its
`error:` lines there instead. A green run is copied and nothing is added. The exit is 0: the
run's own stands through `pipefail`.
"""
import re
import sys

COLOUR = re.compile(r"\x1b\[[0-9;]*m")
# nextest's status of a test that did not pass, its time, its place in the run, its name.
RED = re.compile(
    r"\s*(FAIL(?: \+ LEAK)?|TIMEOUT|LEAK-FAIL|ABORT(?: SIG \d+)?|SIG[A-Z0-9]+|XFAIL)"
    r" \[[^]]*\] (?:\([^)]*\) )?(\S+ \S+)")
PANIC = re.compile(r"\s*thread '([^']+)' .*panicked at (\S+?):?$")
# cargo's and nextest's own errors, and the binary nextest could not list.
UNRUN = re.compile(r"error(?:\[E\d+\])?: .+|  for `[^`]+`, command .+")
MESSAGE, EARLY, MESSAGES = 4000, 3, 6


def command(title, text):
    text = text.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")
    print(f"::error title={title}::{text}", flush=True)


def annotate(title, rows):
    parts = [[]]
    for row in rows:
        row = row[:MESSAGE]
        if parts[-1] and sum(len(r) + 1 for r in parts[-1]) + len(row) > MESSAGE:
            parts.append([])
        parts[-1].append(row)
    if left := sum(len(part) for part in parts[MESSAGES:]):
        parts[MESSAGES - 1].append(f"and {left} more")
    for part in parts[:MESSAGES]:
        command(f"{title}: {len(rows)}", "\n".join(part))


def main():
    reds, panics, unrun, last, raw = {}, {}, [], None, b"\n"
    for raw in sys.stdin.buffer:
        sys.stdout.buffer.write(raw)
        sys.stdout.buffer.flush()
        line = COLOUR.sub("", raw.decode("utf-8", "replace")).rstrip()
        if red := RED.fullmatch(line):
            last = red[2]
            if last not in reds and len(reds) < EARLY:
                command("a red test", f"{red[1]} {last}")
            reds[last] = red[1]
        elif panic := PANIC.fullmatch(line):
            # A red's output follows its status, and two crates may name a test alike.
            if last and panic[1] == last.split(" ", 1)[1]:
                panics.setdefault(last, panic[2])
        elif UNRUN.fullmatch(line):
            unrun.append(line.strip())
    if (reds or unrun) and not raw.endswith(b"\n"):
        print(flush=True)  # a command is read at a line's start alone
    if reds:
        annotate("red tests", [f"{word} {name}" + (f" at {panics[name]}" if name in panics else "")
                               for name, word in sorted(reds.items())])
    elif unrun:
        annotate("the tests did not run", unrun)


main()

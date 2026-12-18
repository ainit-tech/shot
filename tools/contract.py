"""Judges a model's answers to a contract of quality in contracts/, as the admission of the program of models does: the
figures of the contract's rule and whether they pass it. The answers are those the program of models gives, a line for
each example with its `id`; the tests of src/contracts.rs keep the program's own in tmp/contracts.

    py tools/contract.py contracts/shot.blocks/1 tmp/contracts/shot.blocks-1.processor.jsonl

find_blocks/1: the measures of shot-areas (model/compare_answers.py) on the blocks the answer gives, as they are.
  ap75, ap90   AP at IoU 0.75 and 0.9, pooled over the windows in the order of examples.jsonl: the answer's blocks
               best first, each taking the label block it overlaps most of those not yet taken (readings.py, marks
               and average_precision; the IoU in 32-bit floats, as numpy has it there).
  under_mouse  on a grid of points 16 pixels apart, from 8, the share of points where the answer lights up the same
               block as the label, both by Tree::lit of src/blocks.rs (lit.py in shot-areas): the same frame at IoU 0.9
               or higher, or the window for both. A mean over the windows.
find_private/1: an expected piece is found if a piece of the same kind covers it, spaces and signs at its edges aside;
  a piece of `not` is found if any piece covers it as it is written. Byte offsets, in UTF-8.

Plain Python 3.9 or later, nothing to install.
"""

import json
import struct
import sys
import unicodedata
from pathlib import Path

STEP = 16
NEAR = 24
SAME = 0.9


def read_toml(text):
    """The few forms contract.toml has: sections, and keys with strings, numbers and booleans."""
    table, section = {}, {}
    table_of = table
    for line in text.splitlines():
        line = line.split("#", 1)[0].strip() if '"' not in line.split("#", 1)[0] else line.strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith("["):
            section = table.setdefault(line.strip("[]").strip(), {})
            table_of = section
            continue
        key, value = (part.strip() for part in line.split("=", 1))
        if value.startswith('"'):
            value = value[1 : value.index('"', 1)]
        elif value in ("true", "false"):
            value = value == "true"
        else:
            value = float(value.split()[0]) if any(c in value for c in ".e") else int(value.split()[0])
        table_of[key] = value
    return table


def f32(value):
    return struct.unpack("f", struct.pack("f", value))[0]


def box(rect):
    x, y, w, h = rect
    return (x, y, x + w, y + h)


def area(b):
    return max(b[2] - b[0], 0) * max(b[3] - b[1], 0)


def common(a, b):
    return max(min(a[2], b[2]) - max(a[0], b[0]), 0) * max(min(a[3], b[3]) - max(a[1], b[1]), 0)


def iou32(a, b):
    """measure.ious of shot-areas: in 32-bit floats, a small number added to the union."""
    shared = common(a, b)
    union = area(a) + area(b) - shared
    return f32(shared / union) if union else 0.0


def iou(a, b):
    """lit.iou of shot-areas."""
    shared = common(a, b)
    return shared / max(area(a) + area(b) - shared, 1)


def marks(boxes, scores, truth, least):
    right = [False] * len(boxes)
    used = [False] * len(truth)
    for n in sorted(range(len(boxes)), key=lambda n: -scores[n]):
        row = [-1.0 if used[t] else iou32(boxes[n], truth[t]) for t in range(len(truth))]
        if not row:
            break
        best = max(range(len(row)), key=lambda t: (row[t], -t))
        if row[best] >= least:
            used[best] = True
            right[n] = True
    return right


def average_precision(parts):
    scores = [score for part in parts for score in part[0]]
    right = [mark for part in parts for mark in part[1]]
    total = max(sum(part[2] for part in parts), 1)
    order = sorted(range(len(scores)), key=lambda n: -scores[n])
    hits, recall, precision = 0, [], []
    for rank, n in enumerate(order, 1):
        hits += right[n]
        recall.append(hits / total)
        precision.append(hits / rank)
    for n in range(len(precision) - 2, -1, -1):
        precision[n] = max(precision[n], precision[n + 1])
    before, result = 0.0, 0.0
    for r, p in zip(recall, precision):
        result += (r - before) * p
        before = r
    return result


class Lighting:
    """What lights up under the mouse: Tree::lit of src/blocks.rs, as lit.py of shot-areas has it."""

    def __init__(self, blocks):
        # blocks: (box, parent place or None, over); a parent that isn't there, or that of a circle, is the window.
        count = len(blocks)
        self.boxes = [b[0] for b in blocks]
        self.over = [b[2] for b in blocks]
        self.parent = [p if p is not None and 0 <= p < count and p != n else None for n, (_, p, _) in enumerate(blocks)]
        for n in range(count):
            upper, steps = self.parent[n], 1
            while upper is not None:
                if steps > count:
                    self.parent[n] = None
                    break
                upper, steps = self.parent[upper], steps + 1
        self.chains = [self.chain(n) for n in range(count)]
        kids = {}
        for n in range(count):
            kids.setdefault(self.parent[n], []).append(n)
        lying = sorted((n for n in range(count) if self.over[n]), key=lambda n: area(self.boxes[n]))
        self.branches = []
        for top in lying:
            branch, at = [top], 0
            while at < len(branch):
                branch += kids.get(branch[at], [])
                at += 1
            self.branches.append(branch)
        taken = {n for branch in self.branches for n in branch}
        self.rest = [n for n in range(count) if n not in taken]

    def chain(self, n):
        chain = [n]
        while self.parent[chain[-1]] is not None:
            chain.append(self.parent[chain[-1]])
        return chain

    def above(self, upper, lower):
        return upper != lower and upper in self.chains[lower]

    def lit(self, x, y, scale):
        holds = lambda n: self.boxes[n][0] <= x < self.boxes[n][2] and self.boxes[n][1] <= y < self.boxes[n][3]
        layer = next((branch for branch in self.branches if any(holds(n) for n in branch)), self.rest)
        under = [n for n in layer if holds(n)]
        if under:
            return min(under, key=lambda n: (-(len(self.chains[n]) - 1), area(self.boxes[n])))
        away = lambda n: max(self.boxes[n][0] - x, x + 1 - self.boxes[n][2], self.boxes[n][1] - y, y + 1 - self.boxes[n][3], 0)
        near = [n for n in layer if away(n) <= NEAR * scale]
        lowest = [n for n in near if not any(self.above(n, other) for other in near)]
        if len(lowest) < 2:
            return None
        return next((upper for upper in self.chains[lowest[0]][1:] if all(self.above(upper, n) for n in lowest[1:])), None)


def same_under_mouse(given, label, width, height, scale):
    ours, truth = Lighting(given), Lighting(label)
    same = total = 0
    for y in range(STEP // 2, height, STEP):
        for x in range(STEP // 2, width, STEP):
            mine, theirs = ours.lit(x, y, scale), truth.lit(x, y, scale)
            total += 1
            if mine is None:
                same += theirs is None
            elif theirs is not None:
                same += iou(ours.boxes[mine], truth.boxes[theirs]) >= SAME
    return same / max(total, 1)


def blocks(examples, answers, rule):
    parts = {0.75: [], 0.9: []}
    rows = []
    for example in examples:
        answer = answers[example["id"]]
        found = sorted(answer["blocks"], key=lambda b: 0)  # as given
        boxes = [box(b["rect"]) for b in found]
        scores = [b["score"] for b in found]
        truth = [box(b["rect"]) for b in example["expect"]]
        for least in parts:
            parts[least].append((scores, marks(boxes, scores, truth, least), len(truth)))
        given = [(box(b["rect"]), b.get("parent"), bool(b.get("over"))) for b in found]
        label = [(box(b["rect"]), b.get("parent"), bool(b.get("over"))) for b in example["expect"]]
        size = example["input"]
        rows.append((example, same_under_mouse(given, label, size["width"], size["height"], size["scale"])))
    figures = {"ap75": average_precision(parts[0.75]), "ap90": average_precision(parts[0.9]), "under_mouse": sum(s for _, s in rows) / len(rows)}
    wide = [n for n, (example, _) in enumerate(rows) if example.get("slice") == "wide"]
    if wide:
        print(f"the wide slice, {len(wide)} windows: ap75 {average_precision([parts[0.75][n] for n in wide]):.4f}, "
              f"under_mouse {sum(rows[n][1] for n in wide) / len(wide):.4f}")
    print("under the mouse, the lowest windows: " + ", ".join(f"{example['id']} {share:.3f}" for example, share in sorted(rows, key=lambda r: r[1])[:5]))
    passed = all(figures[key] >= rule[key] for key in ("ap75", "ap90", "under_mouse"))
    return figures, passed, []


def core(text, start, end):
    """The piece without the spaces and signs at its edges."""
    edge = lambda c: c.isspace() or unicodedata.category(c)[0] in "PSZ"
    while start < end and edge(text[start]):
        start += 1
    while end > start and edge(text[end - 1]):
        end -= 1
    return start, end


def place(text, piece, id):
    at = text.find(piece)
    if at < 0 or text.find(piece, at + 1) >= 0:
        raise SystemExit(f"example {id}: {piece!r} has to be in the text once")
    return at, at + len(piece)


def private(examples, answers, rule):
    missed = extra = 0
    failed = []
    for example in examples:
        text = example["input"]["text"]
        to_bytes = lambda at: len(text[:at].encode("utf-8"))
        found = answers[example["id"]]["found"]
        covered = lambda start, end, kind=None: any(f["start"] <= to_bytes(start) and f["end"] >= to_bytes(end) and kind in (None, f["kind"]) for f in found)
        for piece in example.get("expect", []):
            if not covered(*core(text, *place(text, piece["text"], example["id"])), piece["kind"]):
                missed += 1
                failed.append(f"{example['id']}: missed {piece['kind']} {piece['text']!r}")
        for piece in example.get("not", []):
            if covered(*place(text, piece, example["id"])):
                extra += 1
                failed.append(f"{example['id']}: found {piece!r}")
    figures = {"missed": missed, "extra": extra}
    return figures, missed <= rule["missed"] and extra <= rule["extra"], failed


def main():
    folder, answers_path = Path(sys.argv[1]), Path(sys.argv[2])
    contract = read_toml((folder / "contract.toml").read_text(encoding="utf-8"))
    examples = [json.loads(line) for line in (folder / "examples.jsonl").read_text(encoding="utf-8").splitlines() if line.strip()]
    answers = {answer["id"]: answer for answer in map(json.loads, answers_path.read_text(encoding="utf-8").splitlines()) if answer}
    lacking = [example["id"] for example in examples if example["id"] not in answers]
    if lacking:
        raise SystemExit(f"no answers to {', '.join(lacking)}")
    judge = {"find_blocks/1": blocks, "find_private/1": private}[contract["task"]]
    figures, passed, failed = judge(examples, answers, contract["pass"])
    one = next(iter(answers.values()))
    print(f"{contract['name']}/{contract['version']}, {len(examples)} examples, {one.get('model')} on the {one.get('device')}")
    for line in failed:
        print("  " + line)
    print("  ".join(f"{key} {value:.4f}" if isinstance(value, float) else f"{key} {value}" for key, value in figures.items()) + f"  rule {contract['pass']}")
    print("passes" if passed else "fails")
    sys.exit(0 if passed else 1)


if __name__ == "__main__":
    main()

"""Synthetic paired tasks for the 04.2 NS recipe. Embedded after cohort_data.
No data files, RNG, model predictions or external services are used here.
All twenty-four evaluation and training question patterns are fixed in advance.
"""
from hashlib import sha256 as _ns_hash


_NS_DIRECT = "Reply A, B or C for the team, X if missing or conflicting. One letter. "
_NS_SELECT = ("Pick query: A=owner(P), B=owner(R), C=owner of P's dependency, "
              "X=owner of R's dependency. One letter. ")
_NS_ASK = (
    (("Who owns {}?", "Who owns the dependency of {}?"),
     ("Which team owns {}?", "Which team owns what {} needs?"),
     ("Find the team for {}.", "Find the team for the dependency of {}."),
     ("Which team handles {}?", "Which team handles the service needed by {}?"),
     ("Give the owner of {}.", "Give the owner of the service {} needs."),
     ("Name the team behind {}.", "Name the team behind the dependency of {}.")),
    (("Who manages {}?", "Who manages the prerequisite for {}?"),
     ("Who looks after {}?", "Who looks after what {} requires?")),
    (("Identify the group responsible for {}.", "Identify the group responsible for what {} relies on."),
     ("Where should I route a ticket for {}?", "Where should I route a ticket for the prerequisite of {}?"),
     ("{} has a fault. Who is on call?", "The service required by {} has a fault. Who is on call?"),
     ("Return the maintainer of {}.", "Return the maintainer of the component used by {}.")),
)
_NS_CODES = "ABCX"


def _ns_problem(split, group, column, attempt):
    # Four successive groups contain all 16 (answer, query) combinations once.
    # This permutation is independent of the order of the rendered facts.
    direct = (2 * group + column) % 4
    query = (direct + group) % 4
    raw = _ns_hash(f"ns1/{split}/{group}/{column}/{attempt}".encode()).digest()
    symbols = ("DEFGHIJKLM", "NOSTUV", "WYZQ")[split]
    left = raw[0] % len(symbols)
    right = (left + 1 + raw[1] % (len(symbols)-1)) % len(symbols)
    dep = (symbols[left], symbols[right])
    if raw[2] & 1:
        dep = dep[::-1]
    slots = ["P", "R", *dep]
    owners = [_NS_CODES[b % 3] for b in raw[3:7]]
    # Each graph contains one absent or disputed owner. Most questions ask
    # about a different entity. The presence of a conflict is not the answer.
    disputed = query if direct == 3 else (query + 1 + raw[7] % 3) % 4
    if direct < 3:
        owners[query] = _NS_CODES[direct]
    conflict = bool((group // 4 + query + split) % 2)
    owners[disputed] = None
    facts = [[p, "depends", d] for p, d in zip(slots[:2], dep)]
    facts.extend([k, "owner", v] for k, v in zip(slots, owners) if v is not None)
    if conflict:
        first = raw[8] % 3
        facts.extend([slots[disputed], "owner", _NS_CODES[i % 3]]
                     for i in (first, first + 1 + raw[9] % 2))
    facts = [fact for _, fact in sorted(zip(raw[10:], facts))]
    frames = _NS_ASK[split]
    variant = raw[19] % len(frames)
    ask = frames[variant][query // 2].format(slots[query % 2])
    text = " ".join(f"{u} {'needs' if rel == 'depends' else 'owner'} {v}."
                    for u, rel, v in facts) + " " + ask
    return dict(facts=facts, text=text, variant=variant,
                pair=_ns_hash(text.encode()).hexdigest(),
                direct=_NS_CODES[direct], intent=_NS_CODES[query])


def ns_problems():
    """Each distinct graph contributes one answer and one intent prompt."""
    seen = set()
    for split, (name, groups) in enumerate((("train", 144), ("valid", 30), ("test", 64))):
        for group in range(groups):
            cases = []
            for column in range(4):
                for attempt in range(32):
                    case = _ns_problem(split, group, column, attempt)
                    key = tuple(sorted(tuple(f) for f in case["facts"]))
                    if key not in seen:
                        seen.add(key)
                        cases.append(case)
                        break
                else:
                    raise ValueError("duplicate NS graph")
            for index, (field, header) in enumerate((("direct", _NS_DIRECT), ("intent", _NS_SELECT))):
                for j in range(4):
                    # Keep 04.1 target order and its balanced mini-batches.
                    code = _NS_CODES[(2*group+index+j) % 4]
                    case = next(c for c in cases if c[field] == code)
                    row = [name, f"{field}/{case['variant']}", header+case["text"], code]
                    yield row, case


def ns_benchmark():
    controls = [row for row in benchmark() if row[0] == "control"]
    return [row for row, _ in ns_problems()] + controls

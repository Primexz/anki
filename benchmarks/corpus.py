"""Deterministic synthetic coding-agent memories and single-answer judgments."""

from dataclasses import dataclass
import hashlib

SIZES = {"1k": 1_000, "10k": 10_000, "100k": 100_000, "1m": 1_000_000}
VERSION = "anki-synthetic-v1"
SERVICES = [
    color + component
    for color in ("amber", "indigo", "silver", "coral", "jade")
    for component in ("ledger", "cart", "bridge", "relay", "vault",
                      "store", "portal", "meter", "queue", "mailer")
]
# Topic, production instruction, natural-language query, sandbox instruction.
TOPICS = [
    ("retry", "Retry requests with exponential backoff and jitter.",
     "How should failed calls be attempted again?", "Replay errors immediately."),
    ("cache", "Invalidate cache entries when the version changes.",
     "When do we evict stale values?", "Disable caching in local runs."),
    ("login", "Authenticate users by verifying the signed session cookie.",
     "How do people sign in?", "Accept the mock identity provider."),
    ("backup", "Schedule database snapshots every six hours.",
     "How often do we save a recovery copy?", "Reset fixtures before each run."),
    ("deploy", "Deploy gradually using a canary release.",
     "How should we ship new builds?", "Recreate the whole stack at once."),
    ("quota", "Throttle clients to sixty requests per minute.",
     "What is the rate limit?", "Allow unlimited traffic."),
    ("migration", "Apply schema migrations before starting workers.",
     "When do table upgrades run?", "Rebuild tables on startup."),
    ("logging", "Redact personal data from structured logs.",
     "Which details must be hidden in diagnostics?", "Print dummy records verbatim."),
    ("rollback", "Roll back to the last healthy release when probes fail.",
     "How do we undo a broken rollout?", "Discard the container."),
    ("timeout", "Abort upstream connections after three seconds.",
     "How long should we wait for a remote response?", "Wait indefinitely."),
]
PAIRS = len(SERVICES) * len(TOPICS)


@dataclass(frozen=True)
class Case:
    group: str
    query: str
    relevant: int
    distractor: int


def cases():
    rows = []
    for i in range(PAIRS):
        service, intent = divmod(i, len(TOPICS))
        name = SERVICES[service]
        topic, _, question, _ = TOPICS[intent]
        if (service + intent) % 2:
            lexical = Case("identifier", f"{name}_{topic}_prod", 2*i, 2*i+1)
        else:
            lexical = Case("keyword", f"{name} production {topic}", 2*i, 2*i+1)
        rows.extend((lexical, Case("paraphrase", f"{name} production: {question}", 2*i, 2*i+1)))
    # Stable across Python versions, no dependence on randomized hash().
    return sorted(rows, key=lambda case: hashlib.sha256(case.query.encode()).digest())


def documents(size):
    """Stream (logical index, API create payload), interleaving targets and noise."""
    if size not in SIZES.values():
        raise ValueError(f"Unknown corpus size {size}")
    for position in range(size):
        # 7919 is coprime to every supported scale, so this is a permutation.
        index = (position * 7919 + 103) % size
        pair, sandbox = divmod(index, 2)
        service, intent = divmod(pair, len(TOPICS))
        name = SERVICES[service % len(SERVICES)]
        topic, production, _, local = TOPICS[intent]
        if pair >= PAIRS:
            name += f"worker{service // len(SERVICES)}"
        stage, suffix = ("sandbox", "test") if sandbox else ("production", "prod")
        instruction = local if sandbox else production
        yield index, {
            "title": f"{name} {stage} {topic}",
            "summary": instruction,
            "content": f"# {topic}\n{instruction}\nApply this rule only in {stage} for {name}.",
            "references": [{"path": f"src/{name}/{topic}.rs", "symbol": f"{name}_{topic}_{suffix}"}],
            "kind": "procedure",
            "project_id": None,
            "importance": "normal",
            "tags": [stage, topic],
        }

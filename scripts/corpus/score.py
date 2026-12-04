"""Agreement and accuracy reports for archived dictation."""

from datetime import datetime, timezone
import json
import random
import re
from statistics import quantiles
from typing import NamedTuple

from corpus import atomic_file, read_jsonl
from models import REGISTRY
from text import words


BOOTSTRAP_SAMPLES = 2000
LANGUAGE_LABELS = {"sv": "sv", "en": "en", "mixed": "mixed", None: "unlabeled"}
MODEL_KEY = re.compile(r"[a-z0-9][a-z0-9.-]*")
ENGLISH_NUMBERS = set("""
zero one two three four five six seven eight nine ten eleven twelve thirteen
fourteen fifteen sixteen seventeen eighteen nineteen twenty thirty forty fifty sixty
seventy eighty ninety hundred hundreds thousand thousands million millions billion
billions trillion trillions first second third fourth fifth sixth seventh eighth ninth
tenth eleventh twelfth thirteenth fourteenth fifteenth sixteenth seventeenth eighteenth
nineteenth twentieth thirtieth fortieth fiftieth sixtieth seventieth eightieth ninetieth
hundredth thousandth millionth billionth trillionth
""".split())
# Swedish joins number words in forms such as etthundratjugofem.
SWEDISH_NUMBERS = re.compile(
    r"(?:"
    r"noll|en|ett|två|tre|fyra|fem|sex|sju|åtta|nio|tio|elva|tolv|tretton|"
    r"fjorton|femton|sexton|sjutton|arton|aderton|nitton|tjugo|tjuge|trettio|fyrtio|"
    r"femtio|sextio|sjuttio|åttio|nittio|hundra|tusen|"
    r"miljon(?:er)?|miljard(?:er)?|biljon(?:er)?|"
    r"först[ae]|andra|tredje|fjärde|femte|sjätte|sjunde|åttonde|nionde|tionde|"
    r"elfte|tolfte|trettonde|fjortonde|femtonde|sextonde|sjuttonde|artonde|adertonde|"
    r"nittonde|tjugonde|trettionde|fyrtionde|femtionde|sextionde|sjuttionde|"
    r"åttionde|nittionde|hundrade|tusende|miljonte|miljardte|biljonte"
    r"){1,16}"
)


class Counts(NamedTuple):
    word_errors: int
    words: int
    character_errors: int
    characters: int


def has_number(tokens):
    return any(
        any(char.isdigit() for char in token)
        or token in ENGLISH_NUMBERS
        or SWEDISH_NUMBERS.fullmatch(token)
        for token in tokens
    )


def edit_distance(expected, actual):
    if expected == actual:
        return 0
    previous = list(range(len(actual) + 1))
    for index, expected_item in enumerate(expected, 1):
        current = [index]
        for offset, actual_item in enumerate(actual, 1):
            current.append(min(
                current[-1] + 1,
                previous[offset] + 1,
                previous[offset - 1] + (expected_item != actual_item),
            ))
        previous = current
    return previous[-1]


def clip_counts(reference, hypothesis):
    reference_chars = "".join(reference)
    hypothesis_chars = "".join(hypothesis)
    return Counts(
        edit_distance(reference, hypothesis), len(reference),
        edit_distance(reference_chars, hypothesis_chars), len(reference_chars),
    )


def pooled(clips):
    if not clips:
        return Counts(0, 0, 0, 0)
    return Counts(*(sum(field) for field in zip(*clips)))


def bootstrap(clips):
    if not any(row.words for row in clips):
        return [], []
    rng = random.Random(0)
    wer, cer = [], []
    for _ in range(BOOTSTRAP_SAMPLES):
        total = pooled(rng.choices(clips, k=len(clips)))
        if total.words:
            wer.append(total.word_errors / total.words)
        if total.characters:
            cer.append(total.character_errors / total.characters)
    return wer, cer


def format_rate(errors, units, estimates):
    if not units:
        return "n/a"
    rate = f"{errors / units:.1%}"
    if not estimates:
        return rate
    if len(estimates) == 1:
        low = high = estimates[0]
    else:
        cutpoints = quantiles(estimates, n=40, method="inclusive")
        low, high = cutpoints[0], cutpoints[-1]
    return f"{rate} [{low:.1%}, {high:.1%}]"


def table(headers):
    return [
        "| " + " | ".join(headers) + " |",
        "| " + " | ".join("---" for _ in headers) + " |",
    ]


def row(*cells):
    return "| " + " | ".join(map(str, cells)) + " |"


def load_hypotheses(root, clips):
    hyp = root / "hyp"
    stored_models = {
        path.name for path in hyp.glob("*")
        if path.is_dir() and MODEL_KEY.fullmatch(path.name)
    }
    texts = {"app": {clip_id: words(clip["app_text"]) for clip_id, clip in clips.items()}}
    errors = {"app": 0}
    for model in dict.fromkeys([*REGISTRY, *sorted(stored_models - {"app"})]):
        texts[model] = {}
        errors[model] = 0
        for path in (hyp / model).glob("*.json"):
            if path.stem not in clips:
                continue
            entry = json.loads(path.read_bytes())
            if entry["error"] is None:
                texts[model][path.stem] = words(entry["text"])
            else:
                errors[model] += 1
    return texts, errors


def coverage_section(texts, errors):
    yield "## Hypotheses"
    yield ""
    yield from table(("Model", "Hypotheses", "Successful", "Errors"))
    for model, predictions in texts.items():
        success = len(predictions)
        yield row(model, success + errors[model], success, errors[model])


def fraction(matches, compared):
    return f"{matches / compared:.1%} ({matches}/{compared})" if compared else "n/a (0/0)"


def agreement_section(texts):
    yield "## Agreement"
    yield ""
    active = {model: predictions for model, predictions in texts.items() if predictions}
    if len(active) < 2:
        yield "At least two models with successful hypotheses are needed to measure agreement."
        return
    comparisons = list(active.values())
    overlap = set.intersection(*(set(model) for model in comparisons))
    agreed = sum(
        all(other[clip_id] == comparisons[0][clip_id] for other in comparisons[1:])
        for clip_id in overlap
    )
    yield f"All-model agreement on clips with every active model is {fraction(agreed, len(overlap))}."
    yield ""
    yield "Each cell compares only clips with successful hypotheses from both models."
    yield ""
    yield from table(("Model", *active))
    for model, left in active.items():
        rates = []
        for right in active.values():
            pair = left.keys() & right.keys()
            equal = sum(left[clip_id] == right[clip_id] for clip_id in pair)
            rates.append(fraction(equal, len(pair)))
        yield row(model, *rates)


def accuracy_section(title, counts, gold, ids):
    yield f"## {title}"
    yield ""
    yield from table((
        "Model", "Language", "Clips", "Reference words", "Reference characters",
        "WER (95% interval)", "CER (95% interval)",
    ))
    groups = {"all": ids}
    languages = {item["language"] for item in gold.values()}
    for language, label in LANGUAGE_LABELS.items():
        if language in languages:
            groups[label] = [clip_id for clip_id in ids if gold[clip_id]["language"] == language]
    for model, by_clip in counts.items():
        for label, group in groups.items():
            samples = [by_clip[clip_id] for clip_id in group if clip_id in by_clip]
            total = pooled(samples)
            wer, cer = bootstrap(samples)
            yield row(
                model, label, len(samples), total.words, total.characters,
                format_rate(total.word_errors, total.words, wer),
                format_rate(total.character_errors, total.characters, cer),
            )


def report(root):
    manifest = root / "clips.jsonl"
    if not manifest.is_file():
        raise ValueError("clips.jsonl is missing. Run ingest first.")
    clips = {clip["id"]: clip for clip in read_jsonl(manifest)}
    gold = {item["id"]: item for item in read_jsonl(root / "gold.jsonl", allow_partial_tail=True)}
    gold = {
        clip_id: gold[clip_id] for clip_id in sorted(clips.keys() & gold.keys())
        if gold[clip_id]["status"] == "verified"
    }
    texts, errors = load_hypotheses(root, clips)
    lines = [
        "# Dictation corpus scores", "",
        f"Archived clips **{len(clips)}**. Verified clips **{len(gold)}**.", "",
        *coverage_section(texts, errors), "", *agreement_section(texts), "",
    ]
    if not gold:
        lines.append("Accuracy scores require verified clips in gold.jsonl.")
        return "\n".join(lines) + "\n"

    references = {clip_id: words(item["text"]) for clip_id, item in gold.items()}
    counts = {
        model: {
            clip_id: clip_counts(reference, predictions[clip_id])
            for clip_id, reference in references.items() if clip_id in predictions
        }
        for model, predictions in texts.items() if predictions or errors[model]
    }
    without_numbers = [
        clip_id for clip_id, reference in references.items()
        if not has_number(reference)
        and not any(has_number(predictions.get(clip_id, ())) for predictions in texts.values())
    ]
    lines.extend([
        "Accuracy uses successful hypotheses and verified references. Rates pool errors across clips.",
        f"Intervals use {BOOTSTRAP_SAMPLES:,} bootstrap resamples of clips.",
        "",
        *accuracy_section("All verified clips", counts, gold, list(gold)),
        "",
        "The subset below excludes a clip when its reference or any successful hypothesis contains a number.",
        "",
        *accuracy_section("Verified clips without numbers", counts, gold, without_numbers),
    ])
    return "\n".join(lines) + "\n"


def score(root):
    markdown = report(root)
    timestamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S.%fZ")
    with atomic_file(root / "runs" / timestamp / "summary.md") as output:
        output.write(markdown.encode())
    print(markdown, end="")

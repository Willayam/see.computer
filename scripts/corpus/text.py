"""Text normalization shared by corpus scoring and review."""

import unicodedata


HESITATIONS = {"um", "uh", "eh", "öh", "hm", "mm"}


def words(text: str) -> list[str]:
    normalized = unicodedata.normalize("NFC", text.lower())
    without_apostrophes = normalized.replace("'", "").replace("’", "")
    tokens = "".join(
        " " if unicodedata.category(char).startswith("P") else char
        for char in without_apostrophes
    )
    return [word for word in tokens.split() if word not in HESITATIONS]

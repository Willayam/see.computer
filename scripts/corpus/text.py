"""Text normalization shared by corpus scoring and review."""

import unicodedata


HESITATIONS = {"um", "uh", "eh", "öh", "hm", "mm"}


class Punctuation(dict):
    """A str.translate table: apostrophes vanish, other punctuation splits words."""

    def __missing__(self, code):
        if chr(code) in "'’":
            self[code] = None
        elif unicodedata.category(chr(code)).startswith("P"):
            self[code] = " "
        else:
            self[code] = code
        return self[code]


PUNCTUATION = Punctuation()


def words(text: str) -> list[str]:
    tokens = unicodedata.normalize("NFC", text.lower()).translate(PUNCTUATION).split()
    return [word for word in tokens if word not in HESITATIONS]

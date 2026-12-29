#!/usr/bin/python3

from io import TextIOWrapper
from dataclasses import dataclass

INPUT_FILE_NAME = ".github/workflows/release-notes.md"
OUTPUT_FILE_NAME = ".github/workflows/release-notes.md"
CATEGORIES = ["feat", "fix", "chore", "ci", "docs"]
CATEGORY_MAPPING = {"feat": "Features", "fix": "Fixes", "docs": "Documentation"}
NO_CAT_NAME = "Additional"
HASH_LINK_BASE = "https://github.com/HuppiFluppi/survey-tool-server/commit/"


@dataclass
class Change:
    """Change consisting of category, component, message and hash"""
    category: str | None
    component: str | None
    message: str
    hash: str
    breaking: bool = False

    @property
    def breaking_prefix(self) -> str:
        return "**BREAKING:** " if self.breaking else ""

    @property
    def change_line_with_cat(self) -> str:
        comp = f"[{self.component}]" if self.component else ""
        prefix = f"{self.breaking_prefix}{self.category}{comp}: " if self.category else ""
        return f"- {prefix}{self.message} ([{self.hash}]({HASH_LINK_BASE}{self.hash})) \n"

    @property
    def change_line_without_cat(self) -> str:
        comp = f"[{self.component}] " if self.component else ""
        return f"- {self.breaking_prefix}{comp}{self.message} ([{self.hash}]({HASH_LINK_BASE}{self.hash})) \n"


# takes a filename/path and returns a list of tuples with category, component, message, hash
def read_git_log(file: str) -> list[Change]:
    out = []
    with open(file, "r") as f:
        for l in f:
            (hash, _, text) = l.strip().partition(" ")
            if not text:
                print(f"Line malformed: {l}")
                exit(1)
            (cat, _, msg) = text.partition(": ")
            if not msg:
                print(f"Line not in conventional commit format: {l}")
                msg = cat
                action = None
                component = None
                breaking = False
            else:
                breaking = cat.endswith("!")
                cat = cat.removesuffix("!")
                (action, _, component) = cat.partition("(")
                component = component.removesuffix(")") or None

            out.append(Change(action, component, msg, hash, breaking))
    return out


# takes a list of notes (format from read_release_notes) and returns a dict with category as key and list of tuple (component, message, hash) as value
def group_release_notes(changes: list[Change]) -> dict[str, list[Change]]:
    out = {}
    for c in changes:
        if not c.category or c.category.lower() not in CATEGORIES:  # no category
            cat = NO_CAT_NAME
        else:
            cat = c.category.lower()

        if cat not in out:
            out[cat] = []

        out[cat].append(c)

    # sorts each cat by component
    for v in out.values():
        v.sort(key=lambda t: t.component if t.component else "")

    return out


# takes grouped notes and writes them to a file in markdown format
def write_release_notes(file: str, breaking: bool, grouped_notes: dict[str, list[Change]]):
    with open(file, "w") as f:

        if breaking:
            f.write(f"## This release contains breaking changes! ## \n")

        for cat in CATEGORIES:
            if cat in grouped_notes:
                _list_notes_for_main_category(f, cat, grouped_notes[cat])

        # lastly, the ones not in CATEGORIES
        if NO_CAT_NAME in grouped_notes:
            _list_notes_for_additional_category(f, NO_CAT_NAME, grouped_notes[NO_CAT_NAME])


def _list_notes_for_main_category(file: TextIOWrapper, cat: str, items: list[Change]):
    c = CATEGORY_MAPPING.get(cat, cat.capitalize())
    file.write(f"### {c} ### \n")
    for i in items:
        file.write(i.change_line_without_cat)

    file.write("\n")


def _list_notes_for_additional_category(file: TextIOWrapper, cat: str, items: list[Change]):
    c = CATEGORY_MAPPING.get(cat, cat.capitalize())
    items.sort(key=lambda t: t.category if t.category else "")

    file.write(f"### {c} ### \n")
    for i in items:
        file.write(i.change_line_with_cat)

    file.write("\n")


if __name__ == "__main__":
    changes = read_git_log(INPUT_FILE_NAME)
    breaking = sum(1 for c in changes if c.breaking)
    print(f"Read {len(changes)} release lines. {breaking} breaking")
    grouped = group_release_notes(changes)
    print(f"Grouped into {len(grouped)} categories")
    write_release_notes(OUTPUT_FILE_NAME, breaking > 0, grouped)
    print("Written release notes \n ✅ Done")

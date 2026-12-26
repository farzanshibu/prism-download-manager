"""Merges a Prism release into the checked-out branch of this fork.

    python scripts/fork/merge-release.py <commit or ref of the release> <tag>

Conflicts that have one right answer are settled here: translations (both sides' texts),
Cargo.lock (theirs, completed by cargo), Markdown (both sides' lines), and code where one side
only added lines next to what the other changed. The tests have the last word on those. Any
other conflict stops with exit code 1 and the names of the files.
"""
import difflib
import json
import pathlib
import subprocess
import sys
import tempfile

LOCALES = "app/src/locales"


def git(*args, check=True):
    return subprocess.run(["git", *args], check=check, capture_output=True, text=True)


def show(ref, path):
    """A file's text at a commit or a merge stage (":1"), or None where it doesn't exist."""
    r = git("show", f"{ref}:{path}", check=False)
    return r.stdout if r.returncode == 0 else None


def write_json(path, data):
    text = json.dumps(data, ensure_ascii=False, indent=2) + "\n"
    pathlib.Path(path).write_text(text, encoding="utf-8")


def merge_catalogs(base, ours, theirs):
    """Theirs, with what this fork added (after the text it follows here) or changed."""
    out = dict(theirs)
    for key, text in ours.items():
        if key in base and key in theirs and text != base[key] and theirs[key] == base[key]:
            out[key] = text
    previous = None
    for key, text in ours.items():
        if key not in base and key not in out:
            items = list(out.items())
            at = next((n + 1 for n, (k, _) in enumerate(items) if k == previous), len(items))
            out = dict([*items[:at], (key, text), *items[at:]])
        previous = key
    return out


def merge_file(path, *options):
    """git's own merge of a conflicted file, or None where a side doesn't have the file."""
    stages = [show(f":{n}", path) for n in (2, 1, 3)]
    if None in stages:
        return None
    with tempfile.TemporaryDirectory() as tmp:
        files = [pathlib.Path(tmp, name) for name in ("ours", "base", "theirs")]
        for f, text in zip(files, stages):
            f.write_text(text, encoding="utf-8")
        return git("merge-file", "-p", *options, *map(str, files), check=False).stdout


def additions(base, side):
    """What a side added, as (line number in the base, lines). None if it changed anything else."""
    ops = difflib.SequenceMatcher(None, base, side, autojunk=False).get_opcodes()
    if any(op not in ("equal", "insert") for op, *_ in ops):
        return None
    return [(at, side[start:end]) for op, at, _, start, end in ops if op == "insert"]


def add_to(base, added, other):
    """The other side with the added lines after (else before) the line they were added at. None
    if it has neither line any more."""
    after, before = {0: 0}, {len(base): len(other)}
    for b, o, count in difflib.SequenceMatcher(None, base, other, autojunk=False).get_matching_blocks():
        for n in range(count):
            before[b + n] = o + n
            after[b + n + 1] = o + n + 1
    out = list(other)
    for at, lines in reversed(added):
        place = after.get(at, before.get(at))
        if place is None:
            return None
        out[place:place] = lines
    return out


def merge_additions(path):
    """Settles the conflicts in which one side only added lines; None if others are left."""
    size = 40
    merged = merge_file(path, "--diff3", f"--marker-size={size}")
    if merged is None:
        return None
    out, parts = [], None
    for line in merged.splitlines(keepends=True):
        mark = line[0] if line[:size] == line[0] * size else ""
        if mark == "<":
            parts = [[]]
        elif mark in ("|", "=") and parts:
            parts.append([])
        elif mark == ">" and parts:
            ours, base, theirs = parts
            parts = None
            for side, other in ((ours, theirs), (theirs, ours)):
                added = additions(base, side)
                both = None if added is None else add_to(base, added, other)
                if both is not None:
                    out += both
                    break
            else:
                return None
        else:
            (out if parts is None else parts[-1]).append(line)
    return "".join(out)


def settle(path):
    """Settles one conflicted file; False when it takes a person."""
    if path.startswith(LOCALES + "/") and path.endswith(".json"):
        stages = [show(f":{n}", path) for n in (1, 2, 3)]
        if None in stages:
            return False
        write_json(path, merge_catalogs(*map(json.loads, stages)))
    elif path == "Cargo.lock":
        git("checkout", "--theirs", "--", path)
        # Adds what only this fork depends on; the rest stays as released.
        subprocess.run(["cargo", "update", "--workspace", "--quiet"], check=True)
    else:
        merged = merge_file(path, "--union") if path.endswith(".md") else merge_additions(path)
        if merged is None:
            return False
        pathlib.Path(path).write_text(merged, encoding="utf-8")
    git("add", "--", path)
    return True


def complete_catalogs(base, ours):
    """A language that is new in the release doesn't have this fork's texts: English until
    someone translates them."""
    reference = f"{LOCALES}/de.json"
    before = json.loads(show(base, reference) or "{}")
    own = [k for k in json.loads(show(ours, reference) or "{}") if k not in before]
    english = json.loads(pathlib.Path(LOCALES, "en.json").read_text(encoding="utf-8"))
    for path in sorted(pathlib.Path(LOCALES).glob("*.json")):
        if path.name == "en.json":
            continue
        catalog = json.loads(path.read_text(encoding="utf-8"))
        missing = [k for k in own if k not in catalog]
        if missing:
            print(f"{path.name}: {len(missing)} texts of this fork in English")
            catalog.update({k: {"other": english[k]["other"]} if k in english else k for k in missing})
            write_json(path, catalog)
            git("add", "--", str(path))


def main():
    release, tag = sys.argv[1:3]
    if git("merge-base", "--is-ancestor", release, "HEAD", check=False).returncode == 0:
        print(f"{tag} is already in")
        return
    ours = git("rev-parse", "HEAD").stdout.strip()
    base = git("merge-base", ours, release).stdout.strip()
    merge = git("merge", "--no-ff", "--no-commit", release, check=False)
    conflicts = git("diff", "--name-only", "--diff-filter=U").stdout.split("\n")[:-1]
    if merge.returncode != 0 and not conflicts:
        sys.exit(merge.stdout + merge.stderr)
    left = [path for path in conflicts if not settle(path)]
    if left:
        git("merge", "--abort")
        sys.exit("These files need a merge by hand:\n  " + "\n  ".join(left))
    message = f"Merge Prism {tag}\n"
    if conflicts:
        message += "\nConflicts settled by scripts/fork/merge-release.py:\n" + "".join(f"  {c}\n" for c in conflicts)
    complete_catalogs(base, ours)
    git("commit", "-m", message)
    print(message)


main()

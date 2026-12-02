#!/usr/bin/env python3
"""Read-only OrcaSlicer release watch for the generated vendor catalog."""
import argparse
import json
import re
import sys
import tempfile
from datetime import datetime, timezone
from pathlib import Path

from generate import VENDORS, default_cache_dir
from profgen.errors import GeneratorError
from profgen.orca_source import ORCA_PINS, _git
from profgen.output import dump_json

RELEASE = re.compile(r"v([0-9]+)\.([0-9]+)\.([0-9]+)")
SHA = re.compile(r"[0-9a-f]{40}")
ALARMS = {"newer_changed", "moved", "missing"}


def release_version(tag: str) -> tuple[int, int, int] | None:
    match = RELEASE.fullmatch(tag)
    return tuple(map(int, match.groups())) if match else None


def _reports(catalog: Path) -> list[dict]:
    paths = sorted(catalog.glob("*/report.json"))
    if not paths:
        raise GeneratorError("в каталоге нет report.json производителей")
    reports = []
    seen = set()
    for path in paths:
        try:
            report = json.loads(path.read_text(encoding="utf-8"))
            vendor_id = report["vendor_id"]
            source = report["source"]
            repo, tag, commit = (source[key] for key in ("repo", "tag", "commit"))
            if not all(isinstance(value, str) and value for value in (vendor_id, repo, tag, commit)):
                raise ValueError("поля источника и vendor_id должны быть непустыми строками")
            if vendor_id not in VENDORS or vendor_id in seen:
                raise ValueError("неизвестный или повторный vendor_id")
            if repo.startswith("-") or any(char.isspace() for char in repo):
                raise ValueError("некорректный source.repo")
            if not SHA.fullmatch(commit):
                raise ValueError("source.commit должен быть полным SHA")
            if tag not in ORCA_PINS or ORCA_PINS[tag][0] != commit:
                raise ValueError("source.tag/source.commit не совпадают с ORCA_PINS")
            if release_version(tag) is None:
                raise ValueError("source.tag не является стабильным выпуском")
        except (ValueError, KeyError, TypeError, UnicodeError) as error:
            raise GeneratorError(f"{path.name} ({path.parent.name}): {error}") from error
        seen.add(vendor_id)
        reports.append({"vendor_id": vendor_id, "repo": repo, "tag": tag, "commit": commit})
    return sorted(reports, key=lambda report: report["vendor_id"])


def _ls_remote_tags(repo: str) -> str:
    # Never run git in the caller's tree: the nightly routine runs the watcher in a
    # `git archive` snapshot without .git (2026-11-09-nightly-origin-main-snapshot-design.md).
    with tempfile.TemporaryDirectory(prefix="orca-tag-watch-") as neutral:
        return _git(Path(neutral), "ls-remote", "--tags", repo)


def _remote_tags(repo: str) -> dict[str, str]:
    refs = {}
    for line in _ls_remote_tags(repo).splitlines():
        try:
            commit, ref = line.split()
        except ValueError as error:
            raise GeneratorError("некорректный ответ git ls-remote") from error
        if not SHA.fullmatch(commit) or not ref.startswith("refs/tags/"):
            raise GeneratorError("некорректный ответ git ls-remote")
        refs[ref.removeprefix("refs/tags/")] = commit
    return {tag: refs.get(f"{tag}^{{}}", commit)
            for tag, commit in refs.items() if not tag.endswith("^{}")}


def _cache(cache_dir: Path, repo: str) -> Path:
    cache = cache_dir / "orca-watch.git"
    if not cache.exists():
        cache.parent.mkdir(parents=True, exist_ok=True)
        _git(cache.parent, "init", "--bare", "-q", str(cache.resolve()))
        _git(cache, "remote", "add", "origin", repo)
    else:
        _git(cache, "remote", "set-url", "origin", repo)
    # Lazy blob reads use this remote; commit/tree comparisons need no blobs.
    _git(cache, "config", "remote.origin.promisor", "true")
    _git(cache, "config", "remote.origin.partialclonefilter", "blob:none")
    return cache


def _ensure_commit(cache: Path, commit: str) -> None:
    try:
        _git(cache, "--no-lazy-fetch", "cat-file", "-e", f"{commit}^{{commit}}")
    except GeneratorError:
        _git(cache, "fetch", "--depth", "1", "--filter=blob:none", "origin", commit)
        _git(cache, "cat-file", "-e", f"{commit}^{{commit}}")


def _vendor_ids(cache: Path, commit: str, vendor_dir: str) -> tuple[str, str]:
    prefix = f"{commit}:resources/profiles/{vendor_dir}"
    return (_git(cache, "rev-parse", "--verify", prefix),
            _git(cache, "rev-parse", "--verify", f"{prefix}.json"))


def _set_version(cache: Path, commit: str, vendor_dir: str) -> str:
    try:
        data = json.loads(_git(cache, "show", f"{commit}:resources/profiles/{vendor_dir}.json"))
        version = data["version"]
        if not isinstance(version, str) or not version:
            raise ValueError("version должна быть непустой строкой")
    except (ValueError, KeyError, TypeError) as error:
        raise GeneratorError(f"некорректная version набора {vendor_dir}: {error}") from error
    return version


def _pin_line(cache: Path, tag: str, commit: str) -> str:
    timestamp = _git(cache, "show", "-s", "--format=%ct", commit)
    try:
        date = datetime.fromtimestamp(int(timestamp), timezone.utc).date().isoformat()
    except (ValueError, OverflowError, OSError) as error:
        raise GeneratorError("некорректная дата коммита OrcaSlicer") from error
    return f'"{tag}": ("{commit}", "{date}T00:00:00Z")'


def _watch(report: dict, tags: dict[str, str], cache_dir: Path) -> dict:
    vendor_id, repo, tag, commit = (report[key] for key in ("vendor_id", "repo", "tag", "commit"))
    vendor_dir = VENDORS[vendor_id].VENDOR_DIR
    found = tags.get(tag)
    newer = sorted((name for name in tags if release_version(name) is not None
                    and release_version(name) > release_version(tag)), key=release_version)
    result = {
        "vendor_id": vendor_id, "vendor_dir": vendor_dir, "repo": repo,
        "state": "current", "current": {
            "tag": tag, "commit": commit, "found_commit": found, "set_version": None,
        },
        "newer_tags": newer, "candidate": None,
    }
    if found is None:
        result["state"] = "missing"
    elif found != commit:
        result["state"] = "moved"
    elif newer:
        latest = newer[-1]
        latest_commit = tags[latest]
        cache = _cache(cache_dir, repo)
        for sha in dict.fromkeys((commit, latest_commit)):
            _ensure_commit(cache, sha)
        changed = _vendor_ids(cache, commit, vendor_dir) != _vendor_ids(cache, latest_commit, vendor_dir)
        result["state"] = "newer_changed" if changed else "newer_same_tree"
        result["candidate"] = {
            "tag": latest, "commit": latest_commit, "set_version": None, "pin_line": None,
        }
        if changed:
            result["current"]["set_version"] = _set_version(cache, commit, vendor_dir)
            result["candidate"]["set_version"] = _set_version(cache, latest_commit, vendor_dir)
            result["candidate"]["pin_line"] = _pin_line(cache, latest, latest_commit)
    return result


def _summary(vendor: dict) -> str:
    current, candidate, state = vendor["current"], vendor["candidate"], vendor["state"]
    prefix = f'{vendor["vendor_id"]}: '
    if state == "current":
        return prefix + f'{current["tag"]} актуален'
    if state == "missing":
        return prefix + f'тег {current["tag"]} исчез, каталог нельзя воспроизвести'
    if state == "moved":
        return prefix + f'тег {current["tag"]} перемещён на {current["found_commit"]}, каталог нельзя воспроизвести'
    if state == "newer_same_tree":
        return prefix + f'OrcaSlicer {candidate["tag"]} не меняет набор {vendor["vendor_dir"]}'
    return prefix + (f'OrcaSlicer {candidate["tag"]} меняет набор {vendor["vendor_dir"]} '
                     f'{current["set_version"]} → {candidate["set_version"]}')


def watch(catalog: Path, cache_dir: Path) -> dict:
    reports = _reports(catalog)
    # Validate every report before any network call. Fetch tags once per repository.
    remotes = {repo: _remote_tags(repo) for repo in sorted({report["repo"] for report in reports})}
    return {"vendors": [_watch(report, remotes[report["repo"]], cache_dir) for report in reports]}


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--catalog", type=Path, default=Path("profiles/catalog"))
    parser.add_argument("--cache-dir", type=Path, default=default_cache_dir())
    args = parser.parse_args(argv)
    try:
        if args.cache_dir.resolve().is_relative_to(args.catalog.resolve()):
            raise GeneratorError("кэш должен находиться вне каталога профилей")
        result = watch(args.catalog, args.cache_dir)
    except (GeneratorError, OSError) as error:
        print(f"ошибка: {error}".replace("\n", " "), file=sys.stderr)
        return 2
    sys.stdout.buffer.write(dump_json(result))
    for vendor in result["vendors"]:
        print(_summary(vendor), file=sys.stderr)
    return int(any(vendor["state"] in ALARMS for vendor in result["vendors"]))


if __name__ == "__main__":
    sys.exit(main())

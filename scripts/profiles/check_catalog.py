#!/usr/bin/env python3
"""Сторож устаревания каталога (profiles.catalog.watch); без сети и записи каталога."""
import argparse
import json
import os
import subprocess
import sys
import tempfile
from collections import Counter
from pathlib import Path

# Не оставлять байт-код в проверяемом дереве, в том числе при запуске из git archive.
sys.dont_write_bytecode = True

from generate import EXIT_ERROR, VENDORS
from profgen.errors import GeneratorError
from profgen.keymap import CARRY_AHEAD, KeyMap, carried_definition, coerce
from profgen.output import dump_json
from profgen.package import SOURCE_SCOPES
from profgen.validate import CONTENT_KIND, KIND_ORDER, validate_vendor

ROOT = Path(__file__).resolve().parents[2]
RESOURCE_DIR = "apps/agent/resources"
INPUT_FIELDS = ("schema_sha256", "schema_version", "libslic3r_keys_sha256", "libslic3r_pin")


def _git(repo: Path, *args: str) -> bytes:
    # Не наследовать GIT_DIR/INDEX_FILE/CONFIG_COUNT и прочие перенаправления вызывающей оболочки.
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1", GIT_TERMINAL_PROMPT="0",
               GIT_NO_LAZY_FETCH="1")
    done = subprocess.run(["git", "-C", str(repo), *args], capture_output=True, env=env, timeout=30)
    if done.returncode:
        raise GeneratorError(f"git {args[0]}: {done.stderr.decode('utf-8', errors='replace').strip()}")
    return done.stdout


def _object(value, where: str) -> dict:
    if not isinstance(value, dict):
        raise GeneratorError(f"{where}: ожидался объект")
    return value


def _read(path: Path) -> dict:
    try:
        return _object(json.loads(path.read_bytes()), str(path))
    except (OSError, ValueError) as exc:
        raise GeneratorError(f"не читается {path}: {exc}") from exc


def _keys(value, where: str) -> list[str]:
    if not isinstance(value, (dict, list)) or not all(isinstance(k, str) for k in value):
        raise GeneratorError(f"{where}: ожидались имена ключей")
    return sorted(value)


def _gained(report: dict, keymap: KeyMap) -> list[str]:
    candidates: set[tuple[str, str]] = set()
    for kind, keys in _object(report["dropped_keys"], "dropped_keys").items():
        if kind not in SOURCE_SCOPES:
            raise GeneratorError(f"dropped_keys: неизвестный вид {kind!r}")
        candidates.update((scope, key) for key in _keys(keys, "dropped_keys") for scope in SOURCE_SCOPES[kind])

    for key in _keys(report["carried_ahead"], "carried_ahead"):
        if key not in CARRY_AHEAD:
            raise GeneratorError(f"carried_ahead: неизвестный ключ {key!r}")
        candidates.add((CARRY_AHEAD[key][0], key))

    rule_keys = _keys(report["rule_keys_outside_schema"], "rule_keys_outside_schema")
    if rule_keys:
        vendor = VENDORS.get(report["vendor_id"])
        if vendor is None:
            raise GeneratorError(f"неизвестные правила производителя {report['vendor_id']!r}")
        for key in rule_keys:
            scopes = {scope for scope, target in vendor.RULE_TARGETS.values() if target == key}
            if not scopes:
                raise GeneratorError(f"неизвестный ключ правила {key!r}")
            candidates.update((scope, key) for scope in scopes)
    gained = {f"{scope}.{key}" for scope, key in candidates if keymap.target(scope, key) is not None}
    # package._derived ищет точное имя. В старых отчётах область не записана:
    # это Machine, кроме двух *_for_nozzle, создаваемых в _shared_doc.
    for key in _keys(report["derived_not_in_schema"], "derived_not_in_schema"):
        kind = next((k for k in ("process", "filament") if key == f"{k}_for_nozzle"), "machine")
        scope = CONTENT_KIND[kind]
        if keymap.has(scope, key):
            gained.add(f"{scope}.{key}")
    return sorted(gained)


def check_vendor(directory: Path, keymap: KeyMap) -> dict:
    report = _read(directory / "report.json")
    inputs = _object(report["inputs"], "report.inputs")
    if not isinstance(report["vendor_id"], str) or report["vendor_id"] != directory.name:
        raise GeneratorError(f"{directory}: vendor_id не совпадает с именем каталога")
    if any(field not in inputs for field in INPUT_FIELDS):
        raise GeneratorError(f"{directory}: report.inputs неполон")
    if type(inputs["schema_version"]) is not int or any(
        not isinstance(inputs[f], str) or not inputs[f] for f in INPUT_FIELDS if f != "schema_version"
    ):
        raise GeneratorError(f"{directory}: неверный тип report.inputs")
    translation = _read(directory / "agent_to_engine.json")
    if not isinstance(translation["defs"], list) or translation["schema_sha256"] != inputs["schema_sha256"]:
        raise GeneratorError(f"{directory}: agent_to_engine не соответствует report.inputs")
    packages = {p.stem: _read(p) for p in sorted((directory / "packages").glob("*.json"))}
    per_model = _object(report["per_model"], "report.per_model")
    if not packages or set(packages) != set(per_model):
        raise GeneratorError(f"{directory}: набор пакетов неполон или не соответствует report.per_model")
    validate_vendor(packages)
    missing, rejected = set(), set()
    version_differs = inputs["schema_version"] != keymap.schema_version
    for model, package in packages.items():
        if package["vendor_id"] != report["vendor_id"] or not package["presets"]:
            raise GeneratorError(f"{directory}: неверный производитель или пустой пакет")
        expected = _object(per_model[model], f"report.per_model.{model}")
        if set(expected) != set(KIND_ORDER):
            raise GeneratorError(f"{model}: в report.per_model ожидались виды пресетов {', '.join(KIND_ORDER)}")
        counts = Counter(preset["kind"] for preset in package["presets"])
        for kind, count in expected.items():
            if type(count) is not int or counts[kind] != count:
                raise GeneratorError(f"{model}: {kind}: в пакете {counts[kind]}, в report.per_model {count!r}")
        for preset in package["presets"]:
            content = preset["content"]
            scope = content["kind"]
            if type(content["schema_version"]) is not int:
                raise GeneratorError(f"{directory}: schema_version пресета не целое число")
            version_differs |= content["schema_version"] != keymap.schema_version
            for key, value in _object(content["values"], "content.values").items():
                sdef = keymap.definition(scope, key) or carried_definition(key, (scope,))
                if sdef is None:
                    missing.add(f"{scope}.{key}")
                    continue
                try:
                    coerce(value, sdef)
                except ValueError as exc:
                    rejected.add((f"{scope}.{key}", str(exc)))
    gained = _gained(report, keymap)
    # Порядок defs не меняет перевод, только содержимое записей.
    ordering = lambda entry: (entry["scope"], entry["key"])
    differs = sorted(translation["defs"], key=ordering) != sorted(keymap.agent_to_engine()["defs"], key=ordering)
    current = dict(zip(INPUT_FIELDS, (keymap.schema_sha256, keymap.schema_version,
                                     keymap.keys_sha256, keymap.libslic3r_pin)))
    if missing or rejected or version_differs or differs:
        verdict = "сломан"
    elif gained:
        verdict = "отстал"
    elif any(inputs[f] != current[f] for f in ("schema_sha256", "libslic3r_keys_sha256")):
        verdict = "хеш устарел"
    else:
        verdict = "свежий"
    return {"vendor": report["vendor_id"], "verdict": verdict, "catalog_inputs": inputs,
            "current_inputs": current, "missing": sorted(missing),
            "rejected": [{"key": key, "reason": reason} for key, reason in sorted(rejected)],
            "gained": gained, "agent_to_engine_differs": differs, "schema_version_differs": version_differs}


def _check(root: Path, schema: Path, keys: Path) -> list[dict]:
    keymap = KeyMap.load(schema, keys, require_alias_targets=False)
    directories = sorted(p for p in root.iterdir() if p.is_dir())
    if not directories:
        raise GeneratorError(f"{root}: нет каталогов производителей")
    results = []
    for directory in directories:
        try:
            results.append(check_vendor(directory, keymap))
        except (KeyError, TypeError, ValueError, AttributeError) as exc:
            raise GeneratorError(f"{directory}: неполный или неверный каталог: {exc}") from exc
    return results


def _run(args) -> dict:
    result = {"ref": args.ref if args.slicer_repo else None, "ref_commit": None, "ref_date": None}
    if args.slicer_repo:
        commit = _git(args.slicer_repo, "rev-parse", "--verify", "--end-of-options", f"{args.ref}^{{commit}}")
        result["ref_commit"] = commit.decode().strip()
        result["ref_date"] = _git(args.slicer_repo, "show", "-s", "--format=%cI", result["ref_commit"]).decode().strip()
        with tempfile.TemporaryDirectory(prefix="profile-catalog-watch-") as tmp:
            schema, keys = Path(tmp) / "schema.json", Path(tmp) / "keys.json"
            for path, name in ((schema, "settings_schema.json"), (keys, "libslic3r_keys.json")):
                path.write_bytes(_git(args.slicer_repo, "show", f"{result['ref_commit']}:{RESOURCE_DIR}/{name}"))
            result["catalogs"] = _check(args.catalog_root, schema, keys)
    else:
        result["catalogs"] = _check(args.catalog_root, args.schema, args.libslic3r_keys)
    # Информационный пин не влияет на вердикт. В снимке без .git он неизвестен.
    result["daemon_libslic3r_pin"] = None
    if (ROOT / ".git").exists():
        entry = _git(ROOT, "ls-tree", "HEAD", "--", "upstream/libslic3r").decode().split()
        if len(entry) >= 3 and entry[0] == "160000":
            result["daemon_libslic3r_pin"] = entry[2]
    return result


def _text(result: dict) -> str:
    lines = []
    if result["ref"]:
        lines.append(f"Slicer {result['ref']}: {result['ref_commit']} ({result['ref_date']})")
    for catalog in result["catalogs"]:
        lines.append(f"{catalog['vendor']}: {catalog['verdict']}")
        for field, label in (("missing", "нет в схеме"), ("gained", "теперь в схеме")):
            if catalog[field]:
                lines.append(f"  {label}: {', '.join(catalog[field])}")
        for rejected in catalog["rejected"]:
            lines.append(f"  не принято: {rejected['key']} ({rejected['reason']})")
        if catalog["schema_version_differs"]:
            lines.append("  версия схемы каталога или пресетов не совпадает с текущей")
        if catalog["agent_to_engine_differs"]:
            lines.append("  перевод agent_to_engine изменился")
        lines.append(f"  пин libslic3r: каталог {catalog['catalog_inputs']['libslic3r_pin']}; "
                     f"схема {catalog['current_inputs']['libslic3r_pin']}; "
                     f"демон {result['daemon_libslic3r_pin'] or 'неизвестен'}")
    return "\n".join(lines)


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Проверить устаревание каталога профилей без сети")
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--slicer-repo", type=Path)
    source.add_argument("--schema", type=Path)
    parser.add_argument("--libslic3r-keys", type=Path)
    parser.add_argument("--ref", default="origin/main")
    parser.add_argument("--catalog-root", type=Path, default=ROOT / "profiles/catalog")
    parser.add_argument("--json", action="store_true")
    try:
        args = parser.parse_args(argv)
        if bool(args.schema) != bool(args.libslic3r_keys):
            parser.error("--schema и --libslic3r-keys нужны вместе, без --slicer-repo")
    except SystemExit as exc:
        return 0 if exc.code == 0 else EXIT_ERROR
    try:
        result = _run(args)
    except (GeneratorError, OSError, ValueError, KeyError, TypeError, AttributeError, subprocess.TimeoutExpired) as exc:
        print(f"ошибка: {exc}".replace("\n", " "), file=sys.stderr)
        return EXIT_ERROR
    print(dump_json(result).decode("utf-8").rstrip() if args.json else _text(result))
    return int(any(catalog["verdict"] != "свежий" for catalog in result["catalogs"]))


if __name__ == "__main__":
    sys.exit(main())

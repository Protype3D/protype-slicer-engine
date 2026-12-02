"""Ручной комплект модели (Д3): пресеты со значениями Protype вместо значений Orca.

Решение Влада 07.11.2026: значения комплекта X-Max 4, на которых уже печатают, не меняются до сверки
с Corpo4. Записи `presets.json` Slicer лежат дословно в `kits/<vendor>.json`, а `source` в файле
говорит, откуда их скопировали. Файл публикует открытое зеркало движка, поэтому `origin` пресетов
указывает на него: закрытый Slicer получателю пакета не нужен. Зеркало переписывает историю (свои коммиты
выпусков, `REVISION` называет коммит демона всего дерева), и коммита демона, где менялся комплект, в нём
нет. Поэтому `origin` называет тег зеркала `slicer-vX.Y.Z` и путь файла, а тег берётся из реестра
`kits/mirror.json`: первый тег, где лежит ровно этот файл (тот же git blob). В сам комплект тег не пишется —
тогда менялся бы его blob и файл в зеркале переставал бы совпадать.
Новая версия комплекта входит в два шага (#3111): пока её blob стоит в поле `pending` реестра, каталог
собирается из опубликованного blob, который достаётся из git, а новая версия собирается всухую.
Машина и экструдер комплекта встают на место машины Orca `replaces`, процесс и пластик добавляются к
пресетам Orca. Из записи берутся `values`, `display_name`, `version` и даты; производитель и модель
у пресета пакетные.
"""
import json
import re
import subprocess
from collections.abc import Mapping
from dataclasses import dataclass
from hashlib import sha1
from pathlib import Path
from typing import Any

from .errors import GeneratorError
from .ids import ID_PATTERN

KIND_OF: dict[str, str] = {"Machine": "machine", "Extruder": "extruder", "Process": "process", "Filament": "filament"}
SOURCE_KEYS = ("repo", "commit", "path", "blob")
FULL_SHA = re.compile(r"^[0-9a-f]{40}$")
MIRROR_TAG = re.compile(r"^slicer-v\d+\.\d+\.\d+$")
LEDGER_FIELDS = ("blob", "tag")
LEDGER_OPTIONAL = ("pending",)
DRY_RUN_TAG = "slicer-v0.0.0"   # тег сборки всухую комплекта из pending: её результат выбрасывается
TWO_STEPS = ("шаг 1 — новый комплект и его blob в поле pending kits/mirror.json, каталог не меняется; "
             "выпуск Slicer публикует комплект в зеркале; шаг 2 — blob и тег выпуска в kits/mirror.json, "
             "pending снять, каталог пересобрать")


@dataclass(frozen=True)
class HandPreset:
    kind: str
    id: str
    display_name: str
    version: int
    created_at: str
    updated_at: str
    label: str
    values: Mapping[str, Any]


@dataclass(frozen=True)
class MachineAdditions:
    """Добавки к ручной машине, которых нет в `presets.json` и которые не двигают голову.

    `from_orca` — ключи, взятые из замещённой машины Orca (`thumbnails`); `bed_assets` — файлы
    стола модели с ключами их показа, как у остальных машин; `drop_start_lines` — строки, которые
    убираются из `machine_start_gcode` целиком (каждая стоит там ровно один раз); `version` — новая
    версия машины, чтобы посеянные копии обновились; `keys` — ровно те ключи, которыми машина
    отходит от `presets.json` (генератор сверяет).
    """
    version: int | None = None
    from_orca: tuple[str, ...] = ()
    bed_assets: bool = False
    keys: tuple[str, ...] = ()
    drop_start_lines: tuple[str, ...] = ()

    def as_report(self) -> dict[str, Any]:
        return {"version": self.version, "from_orca": list(self.from_orca), "bed_assets": self.bed_assets,
                "drop_start_lines": list(self.drop_start_lines), "keys": list(self.keys)}


ADDITION_FIELDS = ("version", "from_orca", "bed_assets", "drop_start_lines", "keys")


@dataclass(frozen=True)
class HandKit:
    model_key: str
    replaces: str
    source: Mapping[str, str]
    presets: Mapping[str, HandPreset]
    path: str
    commit: str
    blob: str
    mirror_tag: str
    additions: MachineAdditions | None = None


@dataclass(frozen=True)
class MirrorRelease:
    """Ручной комплект в открытом зеркале: его git blob и первый тег выпуска, где он лежит ровно таким.

    `pending` — blob следующей версии, которая уже лежит в дереве, но зеркало её ещё не выпустило.
    """
    blob: str
    tag: str
    pending: str | None = None


@dataclass(frozen=True)
class KitInTree:
    """Комплект, из которого собирается каталог, и следующая версия из дерева, если она ждёт выпуска."""
    kit: HandKit
    pending: HandKit | None = None


def git_blob_id(raw: bytes) -> str:
    """Id файла в git (`git hash-object`): по нему файл узнаётся в любом клоне, в том числе в зеркале."""
    return sha1(b"blob %d\0" % len(raw) + raw).hexdigest()


def load_mirror_ledger(path: Path) -> dict[str, MirrorRelease]:
    """Реестр `kits/mirror.json`: путь комплекта в репозитории -> где зеркало его публикует.

    GeneratorError, если реестр не читается или запись не по форме.
    """
    try:
        doc = json.loads(Path(path).read_bytes())
    except (OSError, ValueError) as exc:
        raise GeneratorError(f"реестр зеркала {path} не читается: {exc}") from exc
    kits = doc.get("kits") if isinstance(doc, dict) else None
    if not isinstance(kits, dict):
        raise GeneratorError(f"реестр зеркала {path}: kits не объект")
    return {repo_path: _ledger_entry(entry, f"реестр зеркала {path}: {repo_path}") for repo_path, entry in kits.items()}


def _ledger_entry(entry: Any, where: str) -> MirrorRelease:
    if not isinstance(entry, dict):
        raise GeneratorError(f"{where}: запись не объект")
    extra = sorted(set(entry) - set(LEDGER_FIELDS) - set(LEDGER_OPTIONAL))
    if extra:
        raise GeneratorError(f"{where}: лишние поля {extra}")
    blob, tag = entry.get("blob"), entry.get("tag")
    if not isinstance(blob, str) or not FULL_SHA.fullmatch(blob):
        raise GeneratorError(f"{where}: blob {blob!r} — не полный git blob id")
    if not isinstance(tag, str) or not MIRROR_TAG.fullmatch(tag):
        raise GeneratorError(f"{where}: tag {tag!r} — не тег выпуска зеркала slicer-vX.Y.Z")
    if "pending" not in entry:
        return MirrorRelease(blob, tag)
    pending = entry["pending"]
    if not isinstance(pending, str) or not FULL_SHA.fullmatch(pending) or pending == blob:
        raise GeneratorError(f"{where}: pending {pending!r} — нужен полный git blob id новой версии, не равный blob")
    return MirrorRelease(blob, tag, pending)


def mirror_tag(ledger: Mapping[str, MirrorRelease], repo_path: str, blob: str, where: str) -> str:
    """Тег зеркала, где комплект лежит ровно таким; иначе GeneratorError с порядком действий."""
    release = ledger.get(repo_path)
    if release is None:
        raise GeneratorError(f"ручной комплект {where} ({repo_path}) не опубликован зеркалом: {TWO_STEPS}")
    if release.blob != blob:
        raise GeneratorError(f"ручной комплект {where}: blob {blob} не тот, что зеркало публикует в {release.tag} "
                             f"({release.blob}): {TWO_STEPS}")
    return release.tag


def load_hand_kit(path: Path, repo_path: str, commit: str, ledger: Mapping[str, MirrorRelease]) -> HandKit:
    """Снимок ручного комплекта, лежащий в репозитории по `repo_path` в коммите `commit`.

    `ledger` — реестр зеркала; комплект должен быть опубликован в нём ровно таким.
    GeneratorError, если снимок неполон, противоречив или не опубликован.
    """
    try:
        raw = Path(path).read_bytes()
    except OSError as exc:
        raise GeneratorError(f"ручной комплект {path} не читается: {exc}") from exc
    return parse_hand_kit(raw, str(path), repo_path, commit, ledger)


def parse_hand_kit(raw: bytes, where: str, repo_path: str, commit: str,
                   ledger: Mapping[str, MirrorRelease]) -> HandKit:
    """Разбор байтов комплекта, лежащих в репозитории по `repo_path` в коммите `commit`; `where` — для ошибок."""
    try:
        doc = json.loads(raw)
    except ValueError as exc:
        raise GeneratorError(f"ручной комплект {where} не читается: {exc}") from exc
    if not isinstance(doc, dict):
        raise GeneratorError(f"ручной комплект {where}: не объект")
    if not repo_path:
        raise GeneratorError(f"ручной комплект {where}: пустой path в репозитории")
    if not FULL_SHA.fullmatch(commit):
        raise GeneratorError(f"ручной комплект {where}: commit {commit!r} — не полный sha")
    blob = git_blob_id(raw)
    return _parse(doc, where, repo_path, commit, blob, mirror_tag(ledger, repo_path, blob, where))


def load_committed_kit(path: Path, ledger: Mapping[str, MirrorRelease], *, override_for: Path | None = None) -> KitInTree:
    """Комплект из дерева по правилам реестра (спека 2026-11-15, раздел 4).

    Без `pending` каталог собирается из файла. С `pending`, равным blob файла, — из опубликованного blob,
    который достаётся из git, а файл разбирается как следующая версия для сборки всухую.
    Для явного --hand-kit параметр override_for задаёт путь комплекта производителя в дереве демона.
    Опубликованные байты из тега можно передать отдельным файлом, в том числе вне репозитория.
    """
    try:
        raw = Path(path).read_bytes()
    except OSError as exc:
        raise GeneratorError(f"ручной комплект {path} не читается: {exc}") from exc
    blob = git_blob_id(raw)
    if override_for is not None:
        top, rel = _repo_location(override_for)
        release = ledger.get(rel)
        if release is not None and release.pending is not None and blob == release.blob:
            return KitInTree(parse_hand_kit(raw, str(path), rel, commit_introducing(top, rel, blob), ledger))
    top, rel, commit = _committed(path)
    release = ledger.get(rel)
    if release is None or release.pending is None:
        return KitInTree(parse_hand_kit(raw, str(path), rel, commit, ledger))
    if blob == release.blob:
        if override_for is not None:  # Закоммиченный комплект со своим путём в --mirror-ledger.
            return KitInTree(parse_hand_kit(raw, str(path), rel, commit_introducing(top, rel, blob), ledger))
        raise GeneratorError(f"ручной комплект {path}: pending устарел — в дереве уже опубликованный blob "
                             f"{release.blob} ({release.tag}); комплект вернули назад или забыли снять pending "
                             f"в kits/mirror.json")
    if blob != release.pending:
        raise GeneratorError(f"ручной комплект {path}: blob {blob} — ни опубликованный {release.blob} "
                             f"({release.tag}), ни pending {release.pending}: {TWO_STEPS}")
    published = parse_hand_kit(published_kit_bytes(top, release), f"{rel} ({release.tag})", rel,
                               commit_introducing(top, rel, release.blob), ledger)
    upcoming = parse_hand_kit(raw, str(path), rel, commit, {rel: MirrorRelease(blob, DRY_RUN_TAG)})
    return KitInTree(published, upcoming)


def published_kit_bytes(cwd: Path, release: MirrorRelease) -> bytes:
    """Байты опубликованного комплекта из git по id; GeneratorError, если клон его не держит."""
    try:
        raw = _git(cwd, f"опубликованный комплект {release.blob}", "cat-file", "blob", release.blob)
    except GeneratorError as exc:
        raise GeneratorError(f"опубликованный комплект {release.blob} ({release.tag}) не найден в этом клоне: "
                             f"нужен полный клон или файл из тега {release.tag} через --hand-kit "
                             f"(для отчёта нужна история коммита демона, который ввёл комплект)") from exc
    if git_blob_id(raw) != release.blob:
        raise GeneratorError(f"опубликованный комплект {release.blob}: git отдал байты с другим id")
    return raw


def commit_introducing(cwd: Path, rel: str, blob: str) -> str:
    """Самый новый коммит, менявший `rel`, в котором файл равен `blob`: коммит, что ввёл эту версию."""
    what = f"ручной комплект {rel}"
    history = _git(cwd, what, "log", "--format=%H %P", "--", rel).decode().splitlines()
    for revision in history:
        commit, _, parents = revision.partition(" ")
        # Дерево хранит id даже тогда, когда байты самого blob доступны только через --hand-kit.
        if _git(cwd, what, "ls-tree", "--format=%(objectname)", commit, "--", rel).decode().strip() == blob:
            if not parents:
                # git log считает границу клона корнем. У настоящего корня в самом объекте нет родителя.
                headers = _git(cwd, what, "cat-file", "commit", commit).partition(b"\n\n")[0]
                if b"\nparent " in headers:
                    break
            return commit
    raise GeneratorError(f"{what}: не найден коммит, который ввёл опубликованный blob {blob}; "
                         f"для report.json нужен полный клон демона")


def committed_location(path: Path) -> tuple[str, str]:
    """Путь файла от корня его git-репозитория и последний коммит, менявший его; файл должен быть чист."""
    _, rel, commit = _committed(path)
    return rel, commit


def _repo_location(path: Path) -> tuple[Path, str]:
    what = f"ручной комплект {path}"
    top = Path(_git(Path(path).resolve().parent, what, "rev-parse", "--show-toplevel").decode().strip()).resolve()
    rel = Path(path).resolve().relative_to(top).as_posix()
    return top, rel


def _committed(path: Path) -> tuple[Path, str, str]:
    what = f"ручной комплект {path}"
    top, rel = _repo_location(path)
    dirty = _git(top, what, "status", "--porcelain", "--", rel).strip()
    commit = "" if dirty else _git(top, what, "log", "-1", "--format=%H", "--", rel).decode().strip()
    if not commit:
        raise GeneratorError(f"ручной комплект {rel} незакоммичен: origin пресетов указал бы на коммит без него")
    return top, rel, commit


def _git(cwd: Path, what: str, *args: str) -> bytes:
    try:
        done = subprocess.run(["git", "-C", str(cwd), *args], check=True, capture_output=True)
    except (OSError, subprocess.CalledProcessError) as exc:
        detail = getattr(exc, "stderr", b"") or exc
        text = detail.decode(errors="replace") if isinstance(detail, bytes) else str(detail)
        raise GeneratorError(f"{what}: git не ответил: {text.strip()}") from exc
    return done.stdout


def _text(doc: Mapping[str, Any], key: str, where: str) -> str:
    value = doc.get(key)
    if not isinstance(value, str) or not value:
        raise GeneratorError(f"{where}: поле {key} — не непустая строка")
    return value


def _parse(doc: Mapping[str, Any], where: str, repo_path: str, commit: str, blob: str, tag: str) -> HandKit:
    model_key, replaces = _text(doc, "model", where), _text(doc, "replaces", where)
    source = doc.get("source")
    if not isinstance(source, dict):
        raise GeneratorError(f"{where}: source не объект")
    source = {key: _text(source, key, f"{where} source") for key in SOURCE_KEYS}
    entries = doc.get("presets")
    if not isinstance(entries, list) or not all(isinstance(e, dict) for e in entries):
        raise GeneratorError(f"{where}: presets не список объектов")
    presets = [_preset(e, where) for e in entries]
    by_kind = {p.kind: p for p in presets}
    counts = {kind: sum(1 for p in presets if p.kind == KIND_OF[kind]) for kind in KIND_OF}
    if any(count != 1 for count in counts.values()):
        raise GeneratorError(f"{where}: нужно ровно по одному пресету каждого вида, есть {counts}")
    labels = {p.label for p in presets}
    if len(labels) != 1:
        raise GeneratorError(f"{where}: у пресетов разный bundle_version {sorted(labels)}")
    slots = by_kind["machine"].values.get("extruder_slots")
    if slots != [by_kind["extruder"].id]:
        raise GeneratorError(f"{where}: extruder_slots машины {slots!r} не указывают на экструдер комплекта")
    additions = _additions(doc.get("additions"), where)
    return HandKit(model_key, replaces, source, by_kind, repo_path, commit, blob, tag, additions)


def _additions(raw: Any, where: str) -> MachineAdditions | None:
    if raw is None:
        return None
    if not isinstance(raw, dict):
        raise GeneratorError(f"{where}: additions не объект")
    kinds = sorted(k for k in raw if not k.startswith("_"))
    if kinds != ["machine"]:
        raise GeneratorError(f"{where}: additions бывают только у machine, есть {kinds}")
    machine = raw["machine"]
    if not isinstance(machine, dict):
        raise GeneratorError(f"{where}: additions.machine не объект")
    extra = sorted(set(machine) - set(ADDITION_FIELDS))
    if extra:
        raise GeneratorError(f"{where}: additions.machine — лишние поля {extra}")
    version, from_orca, bed = machine.get("version"), machine.get("from_orca", []), machine.get("bed_assets", False)
    keys = machine.get("keys")
    if not isinstance(keys, list) or not keys or not all(isinstance(k, str) and k for k in keys):
        raise GeneratorError(f"{where}: additions.machine.keys {keys!r} — нужен непустой список ключей")
    if version is not None and (not isinstance(version, int) or isinstance(version, bool) or version < 1):
        raise GeneratorError(f"{where}: additions.machine.version {version!r} — не целое ≥ 1")
    if not isinstance(from_orca, list) or not all(isinstance(k, str) and k for k in from_orca):
        raise GeneratorError(f"{where}: additions.machine.from_orca {from_orca!r} — не список ключей")
    if not isinstance(bed, bool):
        raise GeneratorError(f"{where}: additions.machine.bed_assets {bed!r} — не true/false")
    drop = _start_lines(machine.get("drop_start_lines", []), where)
    return MachineAdditions(version, tuple(from_orca), bed, tuple(sorted(keys)), drop)


def _start_lines(raw: Any, where: str) -> tuple[str, ...]:
    """Строки старта под удаление: непустые, без перевода строки и без повторов."""
    if (not isinstance(raw, list) or not all(isinstance(line, str) and line.strip() and "\n" not in line
                                             for line in raw) or len(set(raw)) != len(raw)):
        raise GeneratorError(f"{where}: additions.machine.drop_start_lines {raw!r} — нужен список разных строк")
    return tuple(raw)


def _preset(entry: Mapping[str, Any], where: str) -> HandPreset:
    kind = entry.get("kind")
    if kind not in KIND_OF:
        raise GeneratorError(f"{where}: вид {kind!r} не из {list(KIND_OF)}")
    pid = entry.get("id")
    if not isinstance(pid, str) or not ID_PATTERN.fullmatch(pid):
        raise GeneratorError(f"{where}: {kind} id {pid!r} не по шаблону С3")
    here = f"{where} {kind} {pid}"
    version, values = entry.get("version"), entry.get("values")
    if not isinstance(version, int) or isinstance(version, bool) or version < 1:
        raise GeneratorError(f"{here}: version {version!r} — не целое ≥ 1")
    if not isinstance(values, dict) or not values:
        raise GeneratorError(f"{here}: values пусты или не объект")
    return HandPreset(KIND_OF[kind], pid, _text(entry, "display_name", here), version,
                      _text(entry, "created_at", here), _text(entry, "updated_at", here),
                      _text(entry, "bundle_version", here), values)

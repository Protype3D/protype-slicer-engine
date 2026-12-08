"""Ассеты стола: STL-модель и SVG-разметка из машинной модели Orca и значения, которые на них ссылаются.

Разметку Orca растягивает на габарит стола, как бы она ни была размечена. Окно Protype берёт её размер
из `width`/`height` корня SVG, а без них — из `viewBox`, как миллиметры (`parseSvgOverlaySize` в Slicer),
и ставит левым нижним углом в `bed_visual_overlay_offset`. Поэтому машина получает масштаб и сдвиг
разметки, при которых она ложится на габарит `printable_area`, как в Orca. У разметок QIDI нет
`width`/`height`, а `viewBox` в десятых долях миллиметра (X-Max 4: 3900 на столе 390), и без масштаба окно
рисовало их вдесятеро больше стола (#6326, #6333).
"""
import hashlib
import io
import re
import xml.etree.ElementTree as ET
from collections.abc import Sequence
from dataclasses import dataclass
from typing import Any

from .errors import GeneratorError
from .orca_tree import MachineModel, VendorTree

MAX_ASSET_BYTES = 8 * 1024 * 1024
ASSET_REF_LENGTH = 32
OVERLAY_SCALE_DIGITS = 6
# Ключи подгонки разметки под стол. Ручной комплект получает их, только если сам назвал их в
# additions.machine.keys: опубликованный комплект их не знает, а его версия без них не поднимется.
OVERLAY_FIT_KEYS = ("bed_visual_overlay_offset_x", "bed_visual_overlay_offset_y",
                    "bed_visual_overlay_scale_x", "bed_visual_overlay_scale_y")
_SVG_NUMBER = re.compile(r"^\s*([+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?)")

# расширение -> (kind, mime, ключ значения машины)
_KINDS = {
    ".stl": ("bed_model", "model/stl", "bed_visual_model_asset"),
    ".svg": ("bed_overlay", "image/svg+xml", "bed_visual_overlay_asset"),
}
_KIND_ORDER = ("bed_model", "bed_overlay")


@dataclass(frozen=True)
class BedAsset:
    kind: str
    asset_ref: str
    mime: str
    data: bytes
    repo_path: str
    value_key: str


def asset_ref(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()[:ASSET_REF_LENGTH]


def _extension(file_name: str) -> str:
    dot = file_name.rfind(".")
    return file_name[dot:].lower() if dot >= 0 else ""


def _load(tree: VendorTree, file_name: str, spec: tuple[str, str, str]) -> BedAsset:
    data, repo_path = tree.vendor_file(file_name)
    if len(data) > MAX_ASSET_BYTES:
        raise GeneratorError(
            f"файл стола {file_name!r} весит {len(data)} байт, предел {MAX_ASSET_BYTES}")
    kind, mime, value_key = spec
    return BedAsset(kind, asset_ref(data), mime, data, repo_path, value_key)


def bed_assets(tree: VendorTree, model: MachineModel, model_key: str) -> tuple[list[BedAsset], list[dict]]:
    assets: list[BedAsset] = []
    skipped: list[dict] = []

    def skip(file_name: str, reason: str) -> None:
        skipped.append({"model": model_key, "file": file_name, "reason": reason})

    for file_name in (model.bed_model, model.bed_texture):
        if not file_name:
            continue
        extension = _extension(file_name)
        if extension in _KINDS:
            assets.append(_load(tree, file_name, _KINDS[extension]))
        elif extension == ".png":
            skip(file_name, "png texture")
        else:
            skip(file_name, "unsupported type")
    if model.hotend_model:
        skip(model.hotend_model, "hotend model")
    assets.sort(key=lambda a: _KIND_ORDER.index(a.kind))
    return assets, skipped


def _svg_number(value: str | None) -> float | None:
    """Длина как у `parseFloat` в окне: ведущее число, единицы отбрасываются; проценты и не-числа — None."""
    if not value or value.strip().endswith("%"):
        return None
    found = _SVG_NUMBER.match(value)
    number = float(found.group(1)) if found else None
    return number if number is not None and number > 0 else None


def _view_box(value: str | None) -> tuple[float, float] | None:
    if not value:
        return None
    parts = [part for part in re.split(r"[\s,]+", value.strip()) if part]
    try:
        numbers = [float(part) for part in parts]
    except ValueError:
        return None
    if len(numbers) != 4 or numbers[2] <= 0 or numbers[3] <= 0:
        return None
    return numbers[2], numbers[3]


def svg_size(asset: BedAsset) -> tuple[float | None, float | None]:
    """Размер разметки, как его читает окно: `width`/`height` корня, иначе `viewBox`.

    None по оси — окно возьмёт размер стола, и масштаб по ней не нужен.
    """
    try:
        _, root = next(ET.iterparse(io.BytesIO(asset.data), events=("start",)))
    except (ET.ParseError, StopIteration) as exc:
        raise GeneratorError(f"разметка стола {asset.repo_path}: не разбирается как XML ({exc})") from None
    if root.tag.rsplit("}", 1)[-1] != "svg":
        raise GeneratorError(f"разметка стола {asset.repo_path}: корень {root.tag!r}, а не svg")
    box = _view_box(root.get("viewBox"))
    width = _svg_number(root.get("width")) or (box[0] if box else None)
    height = _svg_number(root.get("height")) or (box[1] if box else None)
    return width, height


def _bed_box(printable_area: Sequence[Sequence[float]], what: str) -> tuple[float, float, float, float]:
    if not printable_area:
        raise GeneratorError(f"printable_area пуст: {what} не посчитать")
    xs = [float(p[0]) for p in printable_area]
    ys = [float(p[1]) for p in printable_area]
    return min(xs), min(ys), max(xs), max(ys)


def _overlay_fit(asset: BedAsset, printable_area: Sequence[Sequence[float]]) -> dict[str, float]:
    """Масштаб и сдвиг, при которых разметка ложится на габарит стола; ключи по умолчанию не пишутся."""
    x0, y0, x1, y1 = _bed_box(printable_area, "размер разметки стола")
    fit: dict[str, float] = {}
    for axis, size, bed in zip("xy", svg_size(asset), (x1 - x0, y1 - y0)):
        scale = 1.0 if size is None else round(bed / size, OVERLAY_SCALE_DIGITS)
        if scale <= 0:
            raise GeneratorError(f"разметка стола {asset.repo_path}: стол по оси {axis} шириной {bed} мм")
        if scale != 1.0:
            fit[f"bed_visual_overlay_scale_{axis}"] = scale
    if x0 != 0.0 or y0 != 0.0:
        fit.update(bed_visual_overlay_offset_x=x0, bed_visual_overlay_offset_y=y0)
    return fit


def bed_values(assets: Sequence[BedAsset], printable_area: Sequence[Sequence[float]]) -> dict[str, Any]:
    values: dict[str, Any] = {}
    for asset in assets:
        values[asset.value_key] = asset.asset_ref
        if asset.kind == "bed_overlay":
            values["bed_visual_overlay_enabled"] = True
            values.update(_overlay_fit(asset, printable_area))
        elif asset.kind == "bed_model":
            x0, y0, x1, y1 = _bed_box(printable_area, "центр стола")
            values["bed_visual_model_offset_x"] = (x0 + x1) / 2
            values["bed_visual_model_offset_y"] = (y0 + y1) / 2
            values["bed_visual_model_offset_z"] = 0.0
    return values

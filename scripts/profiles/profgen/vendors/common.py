"""Общие правила пределов движения и камеры для профилей производителей."""
import copy
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from typing import Any

from ..limits import ModelLimits, apply_limits, cap_value
from ..rules import RuleHit, RuleResult


@dataclass(frozen=True)
class VendorModel:
    key: str
    orca_name: str
    display_name: str


def machine_limits(model: VendorModel, machine: Mapping[str, Any], limits: ModelLimits) -> RuleResult:
    name = str(machine.get("name", ""))
    values, report = apply_limits(machine, limits)
    hits = [RuleHit("limits", name)] if values != machine else []
    if limits.chamber_max == 0 and values.get("support_chamber_temp_control") != "0":
        values["support_chamber_temp_control"] = "0"
        hits.append(RuleHit("no_chamber_heater", name))
    return RuleResult(values, tuple(hits), report)


def filament_chamber_limit(
    filament: Mapping[str, Any],
    models: Sequence[VendorModel],
    limits: Mapping[str, ModelLimits],
) -> RuleResult:
    """Предел камеры по строжайшей из совместимых моделей."""
    name = str(filament.get("name", ""))
    values = copy.deepcopy(dict(filament))
    hits: list[RuleHit] = []

    if models and "chamber_temperature" in values:
        cap = min(limits[model.key].chamber_max for model in models)
        clamped = cap_value(values["chamber_temperature"], cap)
        if clamped != values["chamber_temperature"]:
            values["chamber_temperature"] = clamped
            hits.append(RuleHit("chamber_clamp", name))

    return RuleResult(values, tuple(hits), {})


def single_extruder_corexy_extras(model: VendorModel, limits: ModelLimits, extruder_id: str) -> dict[str, Any]:
    """Ключи схемы, которых нет в Orca."""
    return {
        "kinematics": "corexy",
        "extruder_count": 1,
        "extruder_slots": [extruder_id],
        "has_chamber_heater": limits.chamber_max > 0,
        "chamber_max_temperature": limits.chamber_max,
    }

"""Профили Elegoo Centauri Carbon из OrcaSlicer."""
from .common import (VendorModel, filament_chamber_limit as filament_rules,
                     machine_limits as machine_rules, single_extruder_corexy_extras as machine_extras)

VENDOR_ID = "elegoo"
VENDOR_DIR = "Elegoo"
VENDOR_NAME = "Elegoo"

MODELS = (
    VendorModel("elegoo-cc", "Elegoo Centauri Carbon", "Elegoo Centauri Carbon"),
    VendorModel("elegoo-cc2", "Elegoo Centauri Carbon 2", "Elegoo Centauri Carbon 2"),
)
VERIFIED = frozenset()
RULE_TARGETS = {
    "no_chamber_heater": ("Machine", "support_chamber_temp_control"),
    "chamber_clamp": ("Filament", "chamber_temperature"),
}

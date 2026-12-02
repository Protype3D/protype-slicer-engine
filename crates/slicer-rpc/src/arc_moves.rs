//! Whether the machine's firmware executes arc moves (G17/G2/G3).
//!
//! libslic3r writes a spiral Z-hop as arcs whenever `z_hop_types` is `Auto
//! Lift` or `Spiral Lift`, regardless of perimeter arc fitting. Protype
//! firmware (CD400) rejects arcs; Klipper runs them only with a
//! `[gcode_arcs]` section, which the QIDI X-Max 4 ships in its factory
//! `printer.cfg`. The slicer cannot tell those machines apart by flavour —
//! both are Klipper — so the machine profile says it: `arc_moves_supported`.
//!
//! The key is the Slicer's, not libslic3r's: `dispatch` drops it from the
//! config overrides and the bridge reads it from `IdexInputs`. Absent means
//! "no": a machine nobody has checked keeps the straight lift.

use serde_json::Value;
use std::collections::BTreeMap;

/// Machine profile key that declares arc support.
pub(crate) const ARC_MOVES_SUPPORTED_KEY: &str = "arc_moves_supported";

/// Reads `arc_moves_supported` from the resolved machine section.
///
/// Accepts the spellings a resolved profile carries for a bool (`true`,
/// `"1"`, `1`, …). Anything else is refused rather than read as "no": a
/// typo would otherwise silently cost the machine its profile's lift.
pub(crate) fn arc_moves_supported(machine: &BTreeMap<String, Value>) -> Result<bool, String> {
    let Some(value) = machine.get(ARC_MOVES_SUPPORTED_KEY) else {
        return Ok(false);
    };
    let parsed = match value {
        Value::Null => Some(false),
        Value::Bool(flag) => Some(*flag),
        Value::Number(n) => match n.as_u64() {
            Some(0) => Some(false),
            Some(1) => Some(true),
            _ => None,
        },
        Value::String(s) => match s.trim() {
            "1" | "true" => Some(true),
            "0" | "false" => Some(false),
            _ => None,
        },
        Value::Array(_) | Value::Object(_) => None,
    };
    parsed.ok_or_else(|| {
        format!("resolved_config.machine.{ARC_MOVES_SUPPORTED_KEY} must be a bool, got {value}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn machine(value: Value) -> BTreeMap<String, Value> {
        BTreeMap::from([(ARC_MOVES_SUPPORTED_KEY.to_string(), value)])
    }

    #[test]
    fn a_machine_that_does_not_say_gets_no_arcs() {
        assert_eq!(arc_moves_supported(&BTreeMap::new()), Ok(false));
        assert_eq!(arc_moves_supported(&machine(Value::Null)), Ok(false));
    }

    #[test]
    fn reads_every_bool_spelling_of_a_resolved_profile() {
        for yes in [json!(true), json!(1), json!("1"), json!("true")] {
            assert_eq!(
                arc_moves_supported(&machine(yes.clone())),
                Ok(true),
                "{yes}"
            );
        }
        for no in [json!(false), json!(0), json!("0"), json!("false")] {
            assert_eq!(arc_moves_supported(&machine(no.clone())), Ok(false), "{no}");
        }
    }

    #[test]
    fn refuses_a_value_that_is_not_a_bool() {
        for bad in [json!("yes"), json!(2), json!([true]), json!({"on": true})] {
            let err = arc_moves_supported(&machine(bad.clone())).expect_err("not a bool");
            assert!(err.contains(ARC_MOVES_SUPPORTED_KEY), "{err}");
        }
    }
}

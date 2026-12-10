//! Emit the layer number the slicer does not.
//!
//! A file that sets `SET_PRINT_STATS_INFO TOTAL_LAYER=<n>` in the start
//! block and never mentions the *current* layer again leaves Klipper's
//! `print_stats.info.current_layer` at `0` for the whole print, and
//! external monitoring is blind: a job that died at minute 51 looked
//! healthy for another half hour.
//!
//! Confirmed on the live machine while writing this — mid-print, it
//! reported `total_layer: 200, current_layer: 0`.
//!
//! The bridge writes the line itself into `layer_change_gcode`, but only
//! for a start block that sets `TOTAL_LAYER`. A preset that sets neither
//! (CD400) got no layer number at all, so every finished slice now goes
//! through [`number_layers`], which adds both. [`annotate_layers`] alone
//! is the `gcode.annotate_layers` RPC, for G-code from other slicers; on a
//! file that reports its layers either pass changes nothing.

use crate::error::GcodeError;
use serde::{Deserialize, Serialize};

/// The marker OrcaSlicer writes at every layer transition.
pub const LAYER_CHANGE_MARKER: &str = ";LAYER_CHANGE";

/// What gets inserted. Klipper's own command, so no macro is needed on
/// the machine.
pub const CURRENT_LAYER_COMMAND: &str = "SET_PRINT_STATS_INFO CURRENT_LAYER=";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayerAnnotation {
    pub gcode: String,
    /// Layer transitions found.
    pub layers: usize,
    pub inserted: usize,
    /// Transitions that already carried the command, left alone so the
    /// pass can be run twice without doubling up.
    pub already_present: usize,
    /// Places where our count disagreed with the slicer's own `M73 L`
    /// progress marker. Empty is the expected result; a non-empty list
    /// means one of the two is wrong and neither should be trusted until
    /// it is resolved.
    pub disagreements: Vec<String>,
}

/// Insert `SET_PRINT_STATS_INFO CURRENT_LAYER=n` at every layer change.
///
/// Numbering is 1-based and cross-checked against `M73 L<n>`, which
/// OrcaSlicer emits independently from its own layer counter. Agreeing
/// with a second signal in the same file is worth more than agreeing
/// with our own arithmetic.
pub fn annotate_layers(gcode: &str) -> Result<LayerAnnotation, GcodeError> {
    let lines: Vec<&str> = gcode.lines().collect();
    if !lines.iter().any(|l| l.trim() == LAYER_CHANGE_MARKER) {
        return Err(GcodeError::NoLayerMarkers);
    }

    let mut out = String::with_capacity(gcode.len() + gcode.len() / 20);
    let mut layer = 0usize;
    let mut inserted = 0usize;
    let mut already_present = 0usize;
    let mut disagreements = Vec::new();
    let finishing_tail = spiral_finishing_tail(&lines);

    let mut cross_check = |index: usize, layer: usize| {
        if let Some(theirs) = slicer_layer_number(&lines, index + 1) {
            if theirs != layer {
                disagreements.push(format!(
                    "line {}: counted layer {layer}, the slicer's own `M73 L{theirs}` says {theirs}",
                    index + 1
                ));
            }
        }
    };

    for (index, line) in lines.iter().enumerate() {
        out.push_str(line);
        out.push('\n');

        if line.trim() != LAYER_CHANGE_MARKER {
            continue;
        }
        if finishing_tail == Some(index) {
            // The last layer again, not a new one: the machine stays on it,
            // and the repeated `M73 L` has to say so.
            cross_check(index, layer);
            continue;
        }
        layer += 1;

        if layer_reports_itself(&lines, index + 1) {
            already_present += 1;
            continue;
        }
        out.push_str(CURRENT_LAYER_COMMAND);
        out.push_str(&layer.to_string());
        out.push('\n');
        inserted += 1;

        cross_check(index, layer);
    }

    Ok(LayerAnnotation {
        gcode: out,
        layers: layer,
        inserted,
        already_present,
        disagreements,
    })
}

/// What tells the machine how many layers there are. Klipper resets
/// `print_stats.info` when a print starts, so it has to be a command in the
/// file, not a comment in its header.
pub const TOTAL_LAYER_COMMAND: &str = "SET_PRINT_STATS_INFO TOTAL_LAYER=";

/// Both layer numbers a Klipper machine reads, after [`number_layers`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayerNumbering {
    pub gcode: String,
    /// Layer transitions found.
    pub layers: usize,
    /// `CURRENT_LAYER` lines added.
    pub inserted: usize,
    /// Layers that already reported themselves and were left alone.
    pub already_present: usize,
    /// Whether this pass wrote `TOTAL_LAYER`. False when the start block
    /// already sets it — a vendor start block, or an earlier run of the pass.
    pub total_inserted: bool,
}

/// Number the layers of a finished slice for the machine: `TOTAL_LAYER=<n>`
/// on the first command of the file, unless the start block sets it, and
/// `CURRENT_LAYER=<n>` on every layer, as [`annotate_layers`] does.
///
/// Without both, `print_stats.info` stays empty on a machine whose preset
/// never mentions them (CD400): the timelapse falls back to a frame every
/// 20 s and job progress has no layer. A file numbered once comes out of a
/// second run unchanged.
///
/// Stricter than [`annotate_layers`]: a disagreement with the slicer's own
/// `M73 L` is an error here, because this pass runs on our own slices,
/// where the two counters come from the same layer index and can only
/// differ if one of the two is broken. The one marker that is not a layer,
/// the spiral vase finishing tail, is the last layer again and is checked as
/// that layer (see `spiral_finishing_tail`).
pub fn number_layers(gcode: &str) -> Result<LayerNumbering, GcodeError> {
    let annotated = annotate_layers(gcode)?;
    if !annotated.disagreements.is_empty() {
        return Err(GcodeError::LayerCountDisagrees {
            report: annotated.disagreements.join("\n"),
        });
    }
    let total_inserted = !start_block_reports_total(&annotated.gcode);
    let mut gcode = annotated.gcode;
    if total_inserted {
        insert_total(&mut gcode, annotated.layers);
    }
    Ok(LayerNumbering {
        gcode,
        layers: annotated.layers,
        inserted: annotated.inserted,
        already_present: annotated.already_present,
        total_inserted,
    })
}

/// Whether anything before the first layer already sets `TOTAL_LAYER`.
fn start_block_reports_total(gcode: &str) -> bool {
    gcode
        .lines()
        .take_while(|l| l.trim() != LAYER_CHANGE_MARKER)
        .any(|l| l.trim().starts_with(TOTAL_LAYER_COMMAND))
}

/// Put `TOTAL_LAYER=<layers>` above the first command of `gcode`, in place:
/// a slice can run to hundreds of megabytes, and the pass that built it left
/// room. Comments and blank lines above — the header, the thumbnails, the
/// print passport — stay where they are.
fn insert_total(gcode: &mut String, layers: usize) {
    let mut at = None;
    let mut offset = 0;
    for line in gcode.split_inclusive('\n') {
        let code = line.trim();
        if code == LAYER_CHANGE_MARKER || (!code.is_empty() && !code.starts_with(';')) {
            at = Some(offset);
            break;
        }
        offset += line.len();
    }
    let at = at.unwrap_or(gcode.len());
    gcode.insert_str(at, &format!("{TOTAL_LAYER_COMMAND}{layers}\n"));
}

/// Whether the layer starting at `from` already carries the command. This
/// pass puts it right after the marker; a slice puts it in
/// `layer_change_gcode`, below the retract and the Z move.
fn layer_reports_itself(lines: &[&str], from: usize) -> bool {
    lines[from..]
        .iter()
        .take_while(|l| l.trim() != LAYER_CHANGE_MARKER)
        .any(|l| l.trim().starts_with(CURRENT_LAYER_COMMAND))
}

/// How far below a `;LAYER_CHANGE` its own header lines can sit. Bounded so a
/// scan does not wander into the following layer and read the wrong one.
const LOOKAHEAD: usize = 25;

/// The line OrcaSlicer's config block carries for a spiral vase slice.
const SPIRAL_MODE_ON: &str = "; spiral_mode = 1";

/// The `;LAYER_CHANGE` of a spiral vase finishing tail, if the file ends with
/// one.
///
/// With spiral vase on and relative extrusion, libslic3r ramps the flow down
/// at the top (`SpiralVase::process_layer`, `transition_out`) by appending a
/// copy of the last layer: every line of it but the moves — the marker, the
/// same `;Z:`, `layer_change_gcode` with the same `M73 L` — and then the
/// layer's path again, flat, at the top height. That is the end of the last
/// layer, not a layer of its own; the slicer's `M73 L` and its `total layers
/// count` both leave it out, and counting it told the machine one layer more
/// than the print has.
///
/// Only that exact shape is taken for a tail: a spiral vase file whose last
/// marker repeats the height of the one before it. Anything else is counted
/// as before, and the tail's own `M73 L` is still checked.
fn spiral_finishing_tail(lines: &[&str]) -> Option<usize> {
    if !lines.iter().rev().any(|l| l.trim() == SPIRAL_MODE_ON) {
        return None;
    }
    let mut markers = lines
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, l)| l.trim() == LAYER_CHANGE_MARKER)
        .map(|(index, _)| index);
    let last = markers.next()?;
    let before = markers.next()?;
    let height = layer_z(lines, last + 1)?;
    (layer_z(lines, before + 1)? == height).then_some(last)
}

/// The height a layer header announces: `;Z:` from OrcaSlicer, `; Z_HEIGHT:`
/// for a Bambu printer profile.
fn layer_z(lines: &[&str], from: usize) -> Option<f64> {
    lines
        .iter()
        .skip(from)
        .take(LOOKAHEAD)
        .take_while(|l| l.trim() != LAYER_CHANGE_MARKER)
        .find_map(|l| {
            let line = l.trim();
            line.strip_prefix(";Z:")
                .or_else(|| line.strip_prefix("; Z_HEIGHT:"))
                .and_then(|z| z.trim().parse().ok())
        })
}

/// The `M73 L<n>` OrcaSlicer emits shortly after each layer change, if it
/// is within the next few lines.
fn slicer_layer_number(lines: &[&str], from: usize) -> Option<usize> {
    lines
        .iter()
        .skip(from)
        .take(LOOKAHEAD)
        .take_while(|l| l.trim() != LAYER_CHANGE_MARKER)
        .find_map(|l| {
            l.trim()
                .strip_prefix("M73 L")
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|n| n.parse().ok())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shaped like real OrcaSlicer output, including the `M73 L` the
    /// cross-check reads.
    fn sliced(layers: usize) -> String {
        let mut out = String::from("; generated\nM73 P0 R3\nG28\n");
        for n in 1..=layers {
            out.push_str(&format!(
                ";LAYER_CHANGE\n;Z:{:.1}\n;HEIGHT:0.2\nG1 E-.2 F1800\nM73 L{n}\nG1 X10 Y10 E.5\n",
                n as f64 * 0.2
            ));
        }
        out
    }

    #[test]
    fn every_layer_change_gets_a_numbered_command() {
        let result = annotate_layers(&sliced(3)).expect("annotates");
        assert_eq!(result.layers, 3);
        assert_eq!(result.inserted, 3);
        for n in 1..=3 {
            assert!(
                result.gcode.contains(&format!("CURRENT_LAYER={n}\n")),
                "layer {n} missing"
            );
        }
    }

    #[test]
    fn the_command_lands_immediately_after_its_marker() {
        let result = annotate_layers(&sliced(2)).unwrap();
        let lines: Vec<&str> = result.gcode.lines().collect();
        let at = lines
            .iter()
            .position(|l| l.trim() == LAYER_CHANGE_MARKER)
            .expect("a marker");
        assert_eq!(lines[at + 1], "SET_PRINT_STATS_INFO CURRENT_LAYER=1");
    }

    #[test]
    fn our_numbering_agrees_with_the_slicers_own_progress_marker() {
        let result = annotate_layers(&sliced(5)).unwrap();
        assert!(
            result.disagreements.is_empty(),
            "disagreed with M73 L: {:?}",
            result.disagreements
        );
    }

    /// The cross-check has to be able to fire, or it is decoration.
    #[test]
    fn a_disagreement_with_the_slicers_marker_is_reported() {
        let tampered = sliced(3).replace("M73 L2", "M73 L7");
        let result = annotate_layers(&tampered).unwrap();
        assert_eq!(result.disagreements.len(), 1);
        assert!(result.disagreements[0].contains("M73 L7"));
    }

    #[test]
    fn running_the_pass_twice_does_not_double_the_commands() {
        let once = annotate_layers(&sliced(4)).unwrap();
        let twice = annotate_layers(&once.gcode).unwrap();
        assert_eq!(twice.inserted, 0);
        assert_eq!(twice.already_present, 4);
        assert_eq!(once.gcode, twice.gcode);
    }

    /// A slice that reports layers itself does so from `layer_change_gcode`,
    /// which libslic3r writes several lines below the marker.
    #[test]
    fn a_layer_that_reports_itself_further_down_is_left_alone() {
        let source = sliced(3).replace(
            "G1 E-.2 F1800\n",
            "G1 E-.2 F1800\nG92 E0\nSET_PRINT_STATS_INFO CURRENT_LAYER=1\n",
        );
        let result = annotate_layers(&source).unwrap();
        assert_eq!(result.inserted, 0);
        assert_eq!(result.already_present, 3);
        assert_eq!(result.gcode, source);
    }

    /// The search must stop at the next layer, or one reporting layer would
    /// hide every silent layer before it.
    #[test]
    fn a_layer_is_not_covered_by_the_report_of_the_next_one() {
        let source =
            sliced(2).replace(";Z:0.4\n", ";Z:0.4\nSET_PRINT_STATS_INFO CURRENT_LAYER=2\n");
        let result = annotate_layers(&source).unwrap();
        assert_eq!(result.inserted, 1);
        assert_eq!(result.already_present, 1);
    }

    #[test]
    fn nothing_else_in_the_file_is_touched() {
        let source = sliced(3);
        let result = annotate_layers(&source).unwrap();
        let stripped: String = result
            .gcode
            .lines()
            .filter(|l| !l.starts_with(CURRENT_LAYER_COMMAND))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(stripped, source);
    }

    #[test]
    fn a_file_with_no_layer_markers_is_refused() {
        let err = annotate_layers("G28\nG1 X10\n").expect_err("not sliced G-code");
        assert!(matches!(err, GcodeError::NoLayerMarkers));
    }

    /// The head of a finished slice: the print passport, Orca's header
    /// block and a blank line, all above the first command.
    fn finished(layers: usize) -> String {
        format!(
            "; PROTYPE_PRINT_RUN:run-1\n; HEADER_BLOCK_START\n; total layer number: {layers}\n\
             ; HEADER_BLOCK_END\n\n{}",
            sliced(layers)
        )
    }

    #[test]
    fn a_silent_slice_gets_the_total_on_its_first_command_and_every_layer_number() {
        let result = number_layers(&finished(3)).expect("numbers");
        assert!(result.total_inserted);
        assert_eq!(result.layers, 3);
        assert_eq!(result.inserted, 3);
        let lines: Vec<&str> = result.gcode.lines().collect();
        let first_command = lines
            .iter()
            .position(|l| !l.trim().is_empty() && !l.trim().starts_with(';'))
            .expect("a command");
        assert_eq!(lines[first_command], "SET_PRINT_STATS_INFO TOTAL_LAYER=3");
        assert_eq!(lines[first_command + 1], "M73 P0 R3");
        assert_eq!(lines[0], "; PROTYPE_PRINT_RUN:run-1");
        for n in 1..=3 {
            assert!(result.gcode.contains(&format!(
                ";LAYER_CHANGE\nSET_PRINT_STATS_INFO CURRENT_LAYER={n}\n"
            )));
        }
    }

    #[test]
    fn the_total_is_set_once_whatever_else_the_file_says() {
        let result = number_layers(&finished(4)).unwrap();
        assert_eq!(result.gcode.matches(TOTAL_LAYER_COMMAND).count(), 1);
    }

    #[test]
    fn numbering_twice_changes_nothing() {
        let once = number_layers(&finished(4)).unwrap();
        let twice = number_layers(&once.gcode).unwrap();
        assert!(!twice.total_inserted);
        assert_eq!(twice.inserted, 0);
        assert_eq!(twice.already_present, 4);
        assert_eq!(once.gcode, twice.gcode);
    }

    /// A vendor start block (QIDI) sets the total from `{total_layer_count}`
    /// itself, and the bridge then reports every layer: nothing to add.
    #[test]
    fn a_start_block_that_sets_the_total_keeps_its_own() {
        let source = finished(2)
            .replace("G28\n", "G28\nSET_PRINT_STATS_INFO TOTAL_LAYER=2\n")
            .replace(
                "G1 E-.2 F1800\n",
                "G1 E-.2 F1800\nSET_PRINT_STATS_INFO CURRENT_LAYER=1\n",
            );
        let result = number_layers(&source).unwrap();
        assert!(!result.total_inserted);
        assert_eq!(result.inserted, 0);
        assert_eq!(result.gcode, source);
    }

    /// Only the start block counts: a total set inside a layer comes too
    /// late for the layers before it.
    #[test]
    fn a_total_set_after_the_first_layer_does_not_count() {
        let source =
            finished(2).replace(";Z:0.4\n", ";Z:0.4\nSET_PRINT_STATS_INFO TOTAL_LAYER=2\n");
        let result = number_layers(&source).unwrap();
        assert!(result.total_inserted);
    }

    #[test]
    fn nothing_but_the_numbers_is_added() {
        let source = finished(3);
        let result = number_layers(&source).unwrap();
        let stripped: String = result
            .gcode
            .lines()
            .filter(|l| !l.starts_with("SET_PRINT_STATS_INFO "))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(stripped, source);
    }

    /// On our own slice the two counters share one layer index; telling the
    /// machine a number one of them contradicts would be guessing.
    #[test]
    fn numbering_refuses_a_count_the_slicers_marker_contradicts() {
        let err = number_layers(&finished(3).replace("M73 L2", "M73 L7")).expect_err("refused");
        match err {
            GcodeError::LayerCountDisagrees { report } => assert!(report.contains("M73 L7")),
            other => panic!("wrong error: {other}"),
        }
    }

    /// A spiral vase slice as libslic3r ends it with relative extrusion: the
    /// last layer's header again — same `;Z:`, same `M73 L` — above the flat
    /// flow ramp-down at the top, and `spiral_mode = 1` in the config block.
    fn spiral(layers: usize) -> String {
        format!(
            "{};LAYER_CHANGE\n;Z:{:.1}\n;HEIGHT:0.2\nG92 E0\nM73 L{layers}\nG1 X12 Y10 E.1\n\
             G1 E-.8 F2700\n; CONFIG_BLOCK_START\n; spiral_mode = 1\n; CONFIG_BLOCK_END\n",
            finished(layers),
            layers as f64 * 0.2
        )
    }

    /// Replace the last `from` in `source`: the tail's header, not the
    /// layer it repeats.
    fn replace_last(source: &str, from: &str, to: &str) -> String {
        let at = source.rfind(from).expect("present");
        format!("{}{to}{}", &source[..at], &source[at + from.len()..])
    }

    #[test]
    fn a_spiral_vase_finishing_tail_is_the_last_layer_not_a_new_one() {
        let result = number_layers(&spiral(3)).expect("numbers a spiral vase slice");
        assert_eq!(result.layers, 3);
        assert_eq!(result.inserted, 3);
        assert!(result
            .gcode
            .contains("SET_PRINT_STATS_INFO TOTAL_LAYER=3\n"));
        assert_eq!(result.gcode.matches(CURRENT_LAYER_COMMAND).count(), 3);
        assert!(!result.gcode.contains("CURRENT_LAYER=4"));
    }

    #[test]
    fn numbering_a_spiral_vase_slice_twice_changes_nothing() {
        let once = number_layers(&spiral(4)).unwrap();
        let twice = number_layers(&once.gcode).unwrap();
        assert_eq!(twice.inserted, 0);
        assert_eq!(twice.already_present, 4);
        assert_eq!(once.gcode, twice.gcode);
    }

    /// The same repeated header in a file that is not a spiral vase is not
    /// excused: there nothing explains it.
    #[test]
    fn a_repeated_last_layer_outside_spiral_vase_is_still_refused() {
        let source = spiral(3).replace("; spiral_mode = 1\n", "; spiral_mode = 0\n");
        let err = number_layers(&source).expect_err("refused");
        assert!(
            matches!(err, GcodeError::LayerCountDisagrees { .. }),
            "{err}"
        );
    }

    /// The tail is checked as the layer it repeats, so a wrong number in it
    /// is still caught.
    #[test]
    fn a_spiral_tail_whose_marker_disagrees_is_refused() {
        let source = replace_last(&spiral(3), "M73 L3\n", "M73 L4\n");
        match number_layers(&source).expect_err("refused") {
            GcodeError::LayerCountDisagrees { report } => {
                assert!(report.contains("counted layer 3"), "{report}");
                assert!(report.contains("M73 L4"), "{report}");
            }
            other => panic!("wrong error: {other}"),
        }
    }

    /// Only a header at the same height is a tail. A last marker one layer
    /// up is a layer, and here its `M73 L` contradicts it.
    #[test]
    fn a_spiral_last_layer_at_a_new_height_is_counted() {
        let source = replace_last(&spiral(3), ";Z:0.6\n", ";Z:0.8\n");
        let err = number_layers(&source).expect_err("refused");
        assert!(
            matches!(err, GcodeError::LayerCountDisagrees { .. }),
            "{err}"
        );
    }

    #[test]
    fn numbering_refuses_a_file_with_no_layers() {
        let err = number_layers("; stub\nG28\nG1 X10\n").expect_err("no layers");
        assert!(matches!(err, GcodeError::NoLayerMarkers));
    }
}

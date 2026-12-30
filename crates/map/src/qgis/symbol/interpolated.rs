//! QGIS's interpolated line: its colour and width follow a value that runs evenly from one end of
//! the line to the other, the colour through a ramp. Read as a stroke that fades between the
//! colours at its ends ([`LineGradient`]); what two colours and one width don't hold is noted.

use super::*;
use crate::symbology::LineGradient;

/// The data-defined settings the values at a line's ends come from.
const COLOR_ENDS: [&str; 2] = ["lineStartColorValue", "lineEndColorValue"];
const WIDTH_ENDS: [&str; 2] = ["lineStartWidthValue", "lineEndWidthValue"];

/// Whether the data-defined setting `name` of `node` is one of an interpolated line's ends, which
/// [`interpolated_line`] reads.
pub(super) fn is_end(node: Node, name: &str) -> bool {
    node.attribute("class") == Some("InterpolatedLine") && (COLOR_ENDS.contains(&name) || WIDTH_ENDS.contains(&name))
}

/// The values the settings `names` give a line's two ends, where both are numbers: not a field's or
/// an expression's, which differ by feature.
fn ends(l: Node, names: [&str; 2]) -> Option<(f64, f64)> {
    let set = active_properties(l);
    let number = |name: &str| {
        let property = set.iter().find(|(n, _)| *n == name)?.1;
        expression(property).or_else(|| option(property, "val"))?.trim().parse::<f64>().ok().filter(|v| v.is_finite())
    };
    Some((number(names[0])?, number(names[1])?))
}

/// The option `name` of a node's `Option`s, at any depth in them.
fn nested<'a, 'i>(l: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    l.children().filter(|c| c.has_tag_name("Option")).flat_map(|c| c.descendants()).find(|o| o.attribute("name") == Some(name))
}

/// The colours of the line's ramp by their value, lowest first. In steps, the last may have no
/// bound (infinity).
fn ramp(l: Node) -> Vec<(f64, Rgba)> {
    let Some(items) = nested(l, "color_ramp_shader_items_list") else { return Vec::new() };
    let mut stops: Vec<(f64, Rgba)> = items
        .children()
        .filter_map(|i| {
            Some((option(i, "value")?.trim().parse::<f64>().ok().filter(|v| !v.is_nan())?, option(i, "color").and_then(color)?))
        })
        .collect();
    stops.sort_by(|a, b| a.0.total_cmp(&b.0));
    stops
}

/// A ramp's colour at `v`, its first or last past its ends: in steps (`stepped`), the first whose
/// value `v` isn't past; else between the two around it. Where the ramp jumps at `v`, the colour just
/// above it (`above`) or just below.
fn color_at(stops: &[(f64, Rgba)], v: f64, stepped: bool, above: bool) -> Option<Rgba> {
    let after = stops.partition_point(|s| s.0 < v || (s.0 == v && above && !stepped));
    let next = stops.get(after).or(stops.last())?;
    let last = after.checked_sub(1).and_then(|i| stops.get(i)).unwrap_or(next);
    let span = next.0 - last.0;
    Some(if !stepped && span > 0.0 { last.1.lerp(next.1, (v - last.0) / span) } else { next.1 })
}

/// Whether two colours are the same but for rounding.
fn alike(a: Rgba, b: Rgba) -> bool {
    [(a.r(), b.r()), (a.g(), b.g()), (a.b(), b.b()), (a.a(), b.a())].iter().all(|(x, y)| x.abs_diff(*y) <= 2)
}

/// The colour, or the two colours it fades between, of an interpolated line (its settings `p`):
/// `None` where it draws none.
fn colours(l: Node, p: &Props, layer: &str, report: &mut Report) -> Option<LineGradient> {
    let same = |c: Rgba| LineGradient { from: c, to: c };
    if prop(p, "coloring_method") != Some("1") {
        return prop(p, "single_color").and_then(color).map(same);
    }
    let setting = |name: &str| nested(l, name).and_then(|o| o.attribute("value")).unwrap_or("0");
    let stepped = setting("color_ramp_shader_type") != "0";
    let mut stops = ramp(l);
    if !stepped {
        stops.retain(|s| s.0.is_finite());
    }
    let (Some(first), Some(last)) = (stops.first(), stops.last()) else {
        report.lost(layer, NoteKind::Skipped, LossCode::DroppedSymbolLayers, "interpolated lines whose colour ramp has no colours");
        return None;
    };
    let mut near = |text: &str| report.lost(layer, NoteKind::Approximated, LossCode::ApproximatedQgisImport, text);
    let Some((start, end)) = ends(l, COLOR_ENDS) else {
        near("interpolated lines coloured by a field or an expression, drawn in one colour, the middle of their ramp");
        let middle = if stepped { stops.get(stops.len() / 2).map(|s| s.1) } else { None };
        return middle.or_else(|| color_at(&stops, first.0 + (last.0 - first.0) / 2.0, false, true)).map(same);
    };
    let at = |v: f64, above: bool| color_at(&stops, v, stepped, above);
    let fade = LineGradient { from: at(start, end > start)?, to: at(end, start > end)? };
    let (low, high) = (start.min(end), start.max(end));
    let undrawn = setting("color_ramp_shader_value_out_of_range") == "1" && (low < first.0 || high > last.0);
    let mut between = stops.iter().filter(|s| s.0 > low && s.0 < high);
    let uneven = (stepped && fade.from != fade.to) || undrawn;
    if uneven || between.any(|(v, c)| !alike(*c, fade.from.lerp(fade.to, (v - start) / (end - start)))) {
        if fade.from.a() == 0 && fade.to.a() == 0 {
            let text = "interpolated lines clear at both ends, which show only between them";
            report.lost(layer, NoteKind::Skipped, LossCode::DroppedSymbolLayers, text);
            return None;
        }
        near("interpolated lines whose colours aren't one even fade, drawn with the colours at their ends alone");
    }
    Some(fade)
}

/// The width of an interpolated line (its settings `p`), in points: one that changes along it, the
/// one halfway.
fn width(l: Node, p: &Props, reference: Option<f64>, layer: &str, report: &mut Report) -> f32 {
    if prop(p, "width_varying_is_variable_width") != Some("1") {
        return size(p, "line_width", reference, layer, report).unwrap_or(0.26 * 96.0 / 25.4);
    }
    let number = |k: &str, new: f64| prop(p, k).and_then(|v| v.trim().parse::<f64>().ok()).filter(|v| v.is_finite()).unwrap_or(new);
    let (low, high) = (number("width_varying_minimum_value", 0.0), number("width_varying_maximum_value", 10.0));
    let (least, most) = (number("width_varying_minimum_width", 0.26), number("width_varying_maximum_width", 3.0));
    let absolute = prop(p, "width_varying_use_absolute_value") == Some("1");
    let ignored = prop(p, "width_varying_ignore_out_of_range") == Some("1");
    // The width at a value, none where it isn't drawn.
    let at = |v: f64| {
        let v = if absolute { v.abs() } else { v };
        let t = if high > low { ((v - low) / (high - low)).clamp(0.0, 1.0) } else { 0.0 };
        (!ignored || (v >= low && v <= high)).then_some(least + (most - least) * t)
    };
    let known = ends(l, WIDTH_ENDS);
    let (start, end) = known.unwrap_or((low, high));
    // It runs evenly from one of these values to the next: the ends, and where it turns between them.
    let turns = [low, high, 0.0, -low, -high].into_iter().filter(|v| *v > start.min(end) && *v < start.max(end));
    if known.is_none() || turns.chain([end]).any(|v| at(v) != at(start)) || at(start).is_none() {
        report.lost(
            layer,
            NoteKind::Approximated,
            LossCode::ApproximatedQgisImport,
            "interpolated lines whose width changes along them, drawn in one width, the one halfway",
        );
    }
    let unit = prop(p, "line_width_unit").or(prop(p, SYMBOL_UNIT));
    let halfway = start + (end - start) / 2.0;
    points(at(halfway).or(at(start)).or(at(end)).unwrap_or(least), unit, reference, layer, report)
}

/// An interpolated line (its settings `p`) as a stroke, drawn from its first vertex to its last;
/// `None` for one that draws nothing.
pub(super) fn interpolated_line(
    l: Node,
    p: &Props,
    reference: Option<f64>,
    levels: bool,
    layer: &str,
    report: &mut Report,
) -> Option<LineStroke> {
    let fade = colours(l, p, layer, report)?;
    if fade.from.a() == 0 && fade.to.a() == 0 {
        return None;
    }
    let one = fade.from == fade.to;
    Some(
        LineStroke {
            color: one.then_some(fade.from),
            gradient: (!one).then_some(fade),
            width: Some(width(l, p, reference, layer, report)),
            level: pass_of(l, levels, layer, report),
            ..LineStroke::default()
        }
        .clamped(),
    )
}

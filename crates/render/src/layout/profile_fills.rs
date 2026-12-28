//! The parts of a profile's section line that lie over a layer's polygons (#5194), each with the
//! colour the layer draws its polygon and its label.

use rustgis_data::{Geometry, GeometryType};
use rustgis_map::layout::ProfileFills;

use super::*;

/// The most places a section crosses its polygons' outlines before they aren't read further.
const MAX_CROSSINGS: usize = 100_000;
/// How many pieces of the line are boxed together, so most sides are set aside at once.
const CHUNK: usize = 32;
/// The most characters of a part's label.
const MAX_LABEL: usize = 100;

/// A stretch of a section line over a polygon: from and to (metres from A), the colour the layer
/// draws that polygon, and its label.
#[derive(Clone, Debug, PartialEq)]
pub struct Band {
    pub from: f64,
    pub to: f64,
    pub colour: Rgba,
    pub label: String,
}

/// What a profile's `fills` give under its curve.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Split {
    /// Along the line in order, none over another.
    pub bands: Vec<Band>,
    /// Why there are none.
    pub why: Option<String>,
    /// A polygon crossed is drawn with stacked patterns, which its colour alone stands for.
    pub patterns: bool,
}

/// The layer `fills` names in `map`, when a profile can be filled by it; `Err` says why not.
fn fills_layer<'a>(map: &'a Map, fills: &ProfileFills) -> Result<&'a rustgis_map::Layer, String> {
    let layer = map.layer_by_name(&fills.layer).ok_or_else(|| format!("the frame's map has no layer '{}'", fills.layer))?;
    if layer.is_raster() || layer.graphics || layer.geometry_type() != GeometryType::Polygon {
        return Err(format!("'{}' isn't a polygon layer", layer.name));
    }
    if layer.source.as_ref().is_some_and(|s| s.chunk_source().is_some()) {
        return Err(format!("'{}' is read in place, a part at a time, not held whole", layer.name));
    }
    if let Some(field) = fills.field.as_ref().filter(|f| layer.dataset.field_index(f).is_none()) {
        return Err(format!("'{}' has no field '{field}'", layer.name));
    }
    Ok(layer)
}

/// A box, as its least and most of x and y.
#[derive(Clone, Copy)]
struct Around([f64; 4]);

impl Around {
    fn of(points: impl IntoIterator<Item = Coord>) -> Around {
        let none = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
        Around(points.into_iter().fold(none, |[a, b, c, d], p| [a.min(p.x), b.min(p.y), c.max(p.x), d.max(p.y)]))
    }

    fn meets(&self, other: &Around) -> bool {
        let ([a, b, c, d], [e, f, g, h]) = (self.0, other.0);
        a <= g && e <= c && b <= h && f <= d
    }
}

fn cross(o: Coord, a: Coord, b: Coord) -> f64 {
    (a.x - o.x) * (b.y - o.y) - (a.y - o.y) * (b.x - o.x)
}

/// Whether the sides `a b` and `c d` cross: half-open both ways, so a corner or a place of the line
/// on a side counts once.
fn crosses(a: Coord, b: Coord, c: Coord, d: Coord) -> bool {
    (cross(a, b, c) > 0.0) != (cross(a, b, d) > 0.0) && (cross(c, d, a) > 0.0) != (cross(c, d, b) > 0.0)
}

/// Whether the polygon of `rings` holds `at`, by the even-odd rule: the sides crossed on the way
/// there from a place outside, counted as the line's own are, so a line that starts on a side
/// agrees with them.
fn holds(rings: &[Vec<Coord>], at: Coord) -> bool {
    let [x, y, ..] = Around::of(rings.iter().flatten().copied()).0;
    let out = Coord::new(x - 1.234_567, y - 0.765_432);
    let sides = rings.iter().flat_map(|r| r.iter().zip(r.iter().cycle().skip(1)));
    sides.filter(|(c, d)| crosses(out, at, **c, **d)).count() % 2 == 1
}

/// The stretches of `line` (places and metres from A, longitudes running on) inside the polygon of
/// `rings`, added to `out` as `(from, to)`; `false` once it has crossed too many sides.
fn inside(line: &[(Coord, f64)], chunks: &[Around], rings: &[Vec<Coord>], crossings: &mut usize, out: &mut Vec<(f64, f64)>) -> bool {
    let (Some(first), Some(last)) = (line.first(), line.last()) else { return true };
    let mut at: Vec<f64> = Vec::new();
    for ring in rings {
        for (&c, &d) in ring.iter().zip(ring.iter().cycle().skip(1)) {
            let side = Around::of([c, d]);
            for (n, _) in chunks.iter().enumerate().filter(|(_, chunk)| chunk.meets(&side)) {
                let piece = line.iter().skip(n * CHUNK).take(CHUNK + 1);
                for ((a, m0), (b, m1)) in piece.clone().zip(piece.skip(1)) {
                    if !crosses(*a, *b, c, d) {
                        continue;
                    }
                    let (ex, ey) = (d.x - c.x, d.y - c.y);
                    let t = ((c.x - a.x) * ey - (c.y - a.y) * ex) / ((b.x - a.x) * ey - (b.y - a.y) * ex);
                    at.push(m0 + (m1 - m0) * t.clamp(0.0, 1.0));
                    *crossings += 1;
                    if *crossings > MAX_CROSSINGS {
                        return false;
                    }
                }
            }
        }
    }
    at.sort_by(f64::total_cmp);
    let mut from = holds(rings, first.0).then_some(first.1);
    for m in at {
        match from.take() {
            Some(from) => out.push((from, m)),
            None => from = Some(m),
        }
    }
    out.extend(from.map(|from| (from, last.1)));
    true
}

/// What `fills` give along `line` on a frame of `map` at 1:`scale`: the polygons the map draws
/// there (its definition query, time and display filters, and classes switched off, leaving theirs
/// out), a later one over an earlier one as they are drawn; with a decimal comma when `comma`.
pub(super) fn split(map: &Map, fills: &ProfileFills, line: &[(Coord, f64)], (scale, comma): (f64, bool)) -> Split {
    let none = |why: String| Split { why: Some(why), ..Split::default() };
    let layer = match fills_layer(map, fills) {
        Ok(layer) => layer,
        Err(why) => return none(why),
    };
    let Ok(to) = layer.dataset.shown_conversion() else {
        return none(format!("'{}' can't be given in longitude and latitude", layer.name));
    };
    let env = Env::default().at_scale(Some(scale));
    let drawn = layer.drawn_rows_with(scale, &env);
    let styler = layer.styler_with(env.clone());
    let classer = layer.renderer.classer_with(&layer.dataset, env);
    let field = fills.field.as_ref().and_then(|f| layer.dataset.field_index(f));
    let opacity = map.layer_opacity(layer);
    let whole = Around::of(line.iter().map(|p| p.0));
    let chunks: Vec<Around> =
        (0..line.len().saturating_sub(1)).step_by(CHUNK).map(|i| Around::of(line.iter().skip(i).take(CHUNK + 1).map(|p| p.0))).collect();
    // Each row's stretches, and its colour and label.
    let mut spans: Vec<(f64, f64, usize)> = Vec::new();
    let mut looks: Vec<(Rgba, String)> = Vec::new();
    let (mut crossings, mut patterns) = (0, false);
    for (row, feature) in layer.dataset.features.rows().enumerate() {
        if row % 4096 == 0 && rustgis_data::progress::check().is_err() {
            break;
        }
        if !drawn.get(row).copied().unwrap_or(false) || styler.switched_off(row) {
            continue;
        }
        let Some(shape) = feature.geometry().and_then(|g| rustgis_data::Dataset::converted_to_lonlat(&to, g)) else { continue };
        let Geometry::Polygon(parts) = &*shape else { continue };
        let mut found = Vec::new();
        for part in parts {
            let own = Around::of(part.iter().flatten().copied());
            // The copy of it a turn away, where the line runs on past 180°.
            for turn in [-360.0, 0.0, 360.0] {
                let [a, b, c, d] = own.0;
                if !whole.meets(&Around([a + turn, b, c + turn, d])) {
                    continue;
                }
                let rings: Vec<Vec<Coord>> = part.iter().map(|r| r.iter().map(|p| Coord::new(p.x + turn, p.y)).collect()).collect();
                if !inside(line, &chunks, &rings, &mut crossings, &mut found) {
                    return none(format!("its section line crosses the outlines of '{}' more than {MAX_CROSSINGS} times", layer.name));
                }
            }
        }
        if found.is_empty() {
            continue;
        }
        let (symbol, _, stacked) = styler.style_and_fills(row);
        let stacked = if stacked.is_empty() { layer.fill_layers.as_slice() } else { stacked };
        let solid = |f: &&rustgis_map::fills::FillLayer| f.pattern == rustgis_map::fills::FillPattern::Solid;
        patterns |= stacked.iter().any(|f| !solid(&f));
        let colour = stacked.iter().rfind(solid).and_then(|f| f.color).unwrap_or(symbol.fill);
        let colour = colour.with_alpha((f32::from(colour.a()) * opacity).round() as u8);
        let label = match field {
            Some(fi) => match layer.dataset.value(row, fi) {
                rustgis_data::ValueRef::Null => String::new(),
                rustgis_data::ValueRef::Text(t) => t.to_string(),
                v => decimal(v.to_string(), comma),
            },
            None => match layer.renderer.class_label(&layer.dataset, row, &classer) {
                Some((label, numbers)) => decimal(label, comma && numbers),
                None => layer.name.clone(),
            },
        };
        let mut chars = label.chars().map(|c| if c.is_control() { ' ' } else { c });
        let mut label: String = chars.by_ref().take(MAX_LABEL).collect();
        // Cut, it says so where it is written.
        if chars.next().is_some() {
            label.push('…');
        }
        spans.extend(found.into_iter().map(|(a, b)| (a, b, looks.len())));
        looks.push((colour, label));
    }
    let bands = bands(&spans, &looks);
    let why = bands.is_empty().then(|| format!("no polygon of '{}' lies along its section line", layer.name));
    Split { bands, why, patterns }
}

/// The stretches `(from, to, look)` as bands in order: where two overlap, the later look's; those
/// that meet with one colour and label, as one.
fn bands(spans: &[(f64, f64, usize)], looks: &[(Rgba, String)]) -> Vec<Band> {
    let mut edges: Vec<(f64, bool, usize)> = spans.iter().flat_map(|&(a, b, n)| [(a, true, n), (b, false, n)]).collect();
    edges.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut open: BTreeMap<usize, usize> = BTreeMap::new();
    let mut out: Vec<Band> = Vec::new();
    let mut before = 0.0;
    for (at, opens, n) in edges {
        // (A stretch under a millimetre on the ground is a corner.)
        if let Some((colour, label)) = open.keys().next_back().and_then(|n| looks.get(*n))
            && at - before > 1e-3
        {
            match out.last_mut() {
                Some(last) if before - last.to <= 1e-3 && last.colour == *colour && last.label == *label => last.to = at,
                _ => out.push(Band { from: before, to: at, colour: *colour, label: label.clone() }),
            }
        }
        before = at;
        let count = open.entry(n).or_default();
        if opens {
            *count += 1;
        } else {
            *count = count.saturating_sub(1);
            if *count == 0 {
                open.remove(&n);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A section that starts or ends on a polygon's side, as one drawn from a boundary does.
    #[test]
    fn a_section_from_or_to_a_side_keeps_its_stretch() {
        let square = [(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0), (0.0, 0.0)].map(|(x, y)| Coord::new(x, y));
        let cases = [
            ((0.0, 15.0), Some((0.0, 10.0))),
            ((0.0, 5.0), Some((0.0, 5.0))),
            ((10.0, 0.0), Some((0.0, 10.0))),
            ((5.0, 10.0), Some((0.0, 5.0))),
            ((5.0, 0.0), Some((0.0, 5.0))),
            ((-5.0, 10.0), Some((5.0, 15.0))),
            ((10.0, 15.0), None),
            ((-5.0, 0.0), None),
        ];
        for turned in [false, true] {
            let mut ring = square.to_vec();
            if turned {
                ring.reverse();
            }
            for ((x0, x1), expected) in cases {
                let line = [(Coord::new(x0, 5.0), 0.0), (Coord::new(x1, 5.0), f64::abs(x1 - x0))];
                let chunks = [Around::of(line.map(|p| p.0))];
                let (mut crossings, mut out) = (0, Vec::new());
                assert!(inside(&line, &chunks, std::slice::from_ref(&ring), &mut crossings, &mut out));
                out.retain(|(a, b)| b - a > 1e-9);
                assert_eq!(out, expected.into_iter().collect::<Vec<_>>(), "from {x0} to {x1}, turned {turned}");
            }
        }
    }
}

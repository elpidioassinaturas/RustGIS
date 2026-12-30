//! A detailed geometry's edges, indexed so that testing whether others meet it compares their edges
//! only with those nearby, for Select Layer By Location and Spatial Join (#6273). Where no edges
//! meet, the outlines near are still gone through once, to tell inside from outside.

use geo::{Coord, Geometry, Intersects, Line, LineString, MultiPolygon, Polygon};
use rustgis_geom::Extent;

use crate::extent_index::ExtentIndex;

/// The edges a run holds. A run is the least the index finds, by the extent of its edges.
const RUN_EDGES: usize = 16;

/// Consecutive edges of one ring or line.
struct Run<'g> {
    /// The vertices of the edges, one more than there are edges.
    coords: &'g [Coord<f64>],
    ext: Extent,
    /// The place of their polygon or line in the parts.
    part: usize,
    /// Whether they are a polygon's hole.
    hole: bool,
}

/// A polygon or a line of a geometry, with its extent (a polygon's is its exterior ring's).
struct Part<'g> {
    shape: Shape<'g>,
    /// Its first vertex: the exterior ring's, or the line's.
    first: Coord<f64>,
    ext: Extent,
}

enum Shape<'g> {
    Polygon(&'g Polygon<f64>),
    Line,
}

impl Part<'_> {
    /// Whether it is a polygon that holds `c`, inside or on its outline.
    fn holds(&self, c: &Coord<f64>) -> bool {
        matches!(self.shape, Shape::Polygon(p) if p.intersects(c))
    }
}

/// The edges of a polygon or line geometry in an index, borrowed from it.
pub(crate) struct EdgeIndex<'g> {
    parts: Vec<Part<'g>>,
    runs: Vec<Run<'g>>,
    index: ExtentIndex,
}

impl<'g> EdgeIndex<'g> {
    /// The fewest vertices given an index. With fewer every edge is compared, which is short, and a
    /// layer of many small features doesn't hold an index for each.
    pub(crate) const MIN_VERTICES: usize = 256;

    /// An index of `g`, or `None` where `g` is tested without one: it has few vertices, is made of
    /// points, or is one [`parts_and_runs`] can't take apart.
    pub(crate) fn new<E>(g: &'g Geometry<f64>, check: impl FnMut() -> Result<(), E>) -> Result<Option<Self>, E> {
        if vertices(g) < Self::MIN_VERTICES {
            return Ok(None);
        }
        let Some((parts, runs)) = parts_and_runs(g) else { return Ok(None) };
        let index = ExtentIndex::build(runs.iter().map(|r| r.ext), false, check)?;
        Ok(Some(Self { parts, runs, index }))
    }

    /// The heap memory the index holds beside the geometry.
    pub(crate) fn storage_bytes(&self) -> usize {
        let parts = self.parts.capacity().saturating_mul(std::mem::size_of::<Part<'_>>());
        let runs = self.runs.capacity().saturating_mul(std::mem::size_of::<Run<'_>>());
        parts.saturating_add(runs).saturating_add(self.index.storage_bytes())
    }

    /// Whether the geometry meets `other`, as geo's `Intersects` answers, or `None` where only
    /// that can say (`other` is points, or [`parts_and_runs`] can't take it apart).
    pub(crate) fn meets(&self, other: &Geometry<f64>) -> Option<bool> {
        let (parts, runs) = parts_and_runs(other)?;
        // Two rules of geo's that matter only for invalid polygons, kept to give the same answer
        // for them: polygons whose exterior rings' extents are apart don't meet, even where a hole
        // lies outside its ring, and two holes meeting don't count.
        let near = |s: &Run<'_>, r: &Run<'_>| match (self.parts.get(s.part), parts.get(r.part)) {
            (Some(a), Some(b)) => a.ext.intersects(&b.ext),
            _ => false,
        };
        let edges_meet = |r: &Run<'_>| {
            self.index.any_candidate(&r.ext, |i| self.runs.get(i).is_some_and(|s| !(s.hole && r.hole) && near(s, r) && s.meets(r)))
        };
        if runs.iter().any(edges_meet) {
            return Some(true);
        }
        // No edges meet, so a part lies wholly inside or outside a polygon, as its first vertex does.
        Some(parts.iter().any(|o| {
            let near = |s: &&Part<'_>| s.ext.intersects(&o.ext);
            self.parts.iter().filter(near).any(|s| s.holds(&o.first) || o.holds(&s.first))
        }))
    }
}

impl Run<'_> {
    /// Whether an edge of this run meets one of `other`'s.
    fn meets(&self, other: &Run<'_>) -> bool {
        self.ext.intersects(&other.ext)
            && edges(self.coords).filter(|a| edge_extent(a).intersects(&other.ext)).any(|a| edges(other.coords).any(|b| a.intersects(&b)))
    }
}

fn edges(coords: &[Coord<f64>]) -> impl Iterator<Item = Line<f64>> + '_ {
    coords.iter().zip(coords.iter().skip(1)).map(|(a, b)| Line::new(*a, *b))
}

fn edge_extent(l: &Line<f64>) -> Extent {
    extent(&[l.start, l.end])
}

fn extent(coords: &[Coord<f64>]) -> Extent {
    coords.iter().fold(Extent::EMPTY, |mut e, c| {
        e.expand(rustgis_geom::Coord::new(c.x, c.y));
        e
    })
}

/// How many vertices a polygon or line geometry has; 0 for any other.
fn vertices(g: &Geometry<f64>) -> usize {
    match g {
        Geometry::MultiLineString(lines) => lines.0.iter().map(|l| l.0.len()).sum(),
        Geometry::MultiPolygon(MultiPolygon(polygons)) => {
            polygons.iter().map(|p| p.exterior().0.len() + p.interiors().iter().map(|r| r.0.len()).sum::<usize>()).sum()
        }
        _ => 0,
    }
}

/// A geometry's polygons or lines and their edges in runs. `None` for points, and for what geo
/// tests in ways of its own: a vertex that isn't finite, a ring or line of one vertex, and holes
/// without an exterior ring.
fn parts_and_runs(g: &Geometry<f64>) -> Option<(Vec<Part<'_>>, Vec<Run<'_>>)> {
    let mut parts = Vec::new();
    let mut runs = Vec::with_capacity(vertices(g).div_ceil(RUN_EDGES));
    match g {
        Geometry::MultiLineString(lines) => {
            parts.reserve_exact(lines.0.len());
            for l in &lines.0 {
                let ext = add_runs(l, parts.len(), false, &mut runs)?;
                parts.extend(l.0.first().map(|first| Part { shape: Shape::Line, first: *first, ext }));
            }
        }
        Geometry::MultiPolygon(polygons) => {
            parts.reserve_exact(polygons.0.len());
            for p in &polygons.0 {
                if p.exterior().0.is_empty() && !p.interiors().is_empty() {
                    return None;
                }
                let ext = add_runs(p.exterior(), parts.len(), false, &mut runs)?;
                for hole in p.interiors() {
                    add_runs(hole, parts.len(), true, &mut runs)?;
                }
                parts.extend(p.exterior().0.first().map(|first| Part { shape: Shape::Polygon(p), first: *first, ext }));
            }
        }
        _ => return None,
    }
    Some((parts, runs))
}

/// Adds the edges of a ring or line of the part at `part` to `runs` and gives its extent, or `None`
/// where [`parts_and_runs`] can't take it.
fn add_runs<'g>(line: &'g LineString<f64>, part: usize, hole: bool, runs: &mut Vec<Run<'g>>) -> Option<Extent> {
    let coords = line.0.as_slice();
    if coords.len() == 1 || coords.iter().any(|c| !c.x.is_finite() || !c.y.is_finite()) {
        return None;
    }
    let mut all = Extent::EMPTY;
    let mut rest = coords;
    while rest.len() > 1 {
        // A run ends on the vertex the next one starts at.
        let run = rest.get(..=RUN_EDGES).unwrap_or(rest);
        let ext = extent(run);
        all = all.union(&ext);
        runs.push(Run { coords: run, ext, part, hole });
        rest = rest.get(RUN_EDGES..).unwrap_or_default();
    }
    Some(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use geo::MultiLineString;

    fn rng(mut seed: u64) -> impl FnMut() -> f64 {
        move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % 1_000_003) as f64 / 1_000_003.0
        }
    }

    /// A wavy ring of `n` edges.
    fn ring(x: f64, y: f64, r: f64, n: usize) -> LineString<f64> {
        let at = |i: usize| {
            let a = std::f64::consts::TAU * (i % n) as f64 / n as f64;
            let r = r * (1.0 + 0.2 * (7.0 * a).sin());
            Coord { x: x + r * a.cos(), y: y + r * a.sin() }
        };
        LineString((0..=n).map(at).collect())
    }

    fn index(g: &Geometry<f64>) -> EdgeIndex<'_> {
        EdgeIndex::new(g, || Ok::<_, ()>(())).unwrap().expect("an index")
    }

    #[test]
    fn an_edge_index_answers_as_geo_does() {
        // Two outlines, the first with two holes and an island in one of them.
        let outline = Geometry::MultiPolygon(MultiPolygon(vec![
            Polygon::new(ring(0.0, 0.0, 10.0, 900), vec![ring(-4.0, 0.0, 2.5, 90), ring(4.0, 0.0, 2.5, 7)]),
            Polygon::new(ring(4.0, 0.0, 1.0, 40), vec![]),
            Polygon::new(ring(20.0, 3.0, 5.0, 300), vec![]),
        ]));
        let river = Geometry::MultiLineString(MultiLineString(vec![
            LineString((0..700).map(|i| Coord { x: -12.0 + f64::from(i) * 0.05, y: (f64::from(i) * 0.03).sin() * 6.0 }).collect()),
            LineString(vec![Coord { x: 4.0, y: 0.1 }, Coord { x: 4.1, y: 0.0 }]),
        ]));
        let mut next = rng(7);
        let mut answers = [[0usize; 2]; 2];
        for (k, detailed) in [&outline, &river].into_iter().enumerate() {
            let index = index(detailed);
            for i in 0..3000 {
                let (x, y) = (next() * 44.0 - 14.0, next() * 26.0 - 13.0);
                let r = [0.05, 0.4, 2.0, 12.0][i % 4];
                let other = match i % 3 {
                    0 => Geometry::MultiPolygon(MultiPolygon(vec![Polygon::new(ring(x, y, r, 5 + i % 60), vec![])])),
                    1 => Geometry::MultiPolygon(MultiPolygon(vec![
                        Polygon::new(ring(x, y, r, 40), vec![ring(x, y, r * 0.7, 40)]),
                        Polygon::new(ring(y, x, r * 0.1, 4), vec![]),
                    ])),
                    _ => Geometry::MultiLineString(MultiLineString(vec![LineString(vec![
                        Coord { x, y },
                        Coord { x: x + r, y: y - r },
                        Coord { x: x + r * 0.5, y: y + r },
                    ])])),
                };
                let geo = detailed.intersects(&other);
                assert_eq!(index.meets(&other), Some(geo), "case {i} of {k}: {other:?}");
                answers[k][usize::from(geo)] += 1;
            }
        }
        assert!(answers.iter().flatten().all(|n| *n > 300), "both answers were tried: {answers:?}");
    }

    /// Polygons no valid layer holds are answered as geo answers them too: holes outside their ring
    /// or across it, holes meeting only holes, rings that cross themselves, overlapping parts.
    #[test]
    fn an_edge_index_answers_as_geo_does_for_invalid_polygons() {
        let mut next = rng(11);
        let mut shape = |edges: usize, spread: f64| {
            let mut at = |r: f64, n: usize| ring((next() - 0.5) * spread, (next() - 0.5) * spread, r * (0.2 + next()), n);
            let mut twisted = at(4.0, 40);
            twisted.0.swap(3, 20);
            Geometry::MultiPolygon(MultiPolygon(vec![
                Polygon::new(at(5.0, edges), vec![at(4.0, 30), at(2.0, 30)]),
                Polygon::new(twisted, vec![at(3.0, 12)]),
            ]))
        };
        let mut answers = [0usize; 2];
        for _ in 0..40 {
            let detailed = shape(300, 30.0);
            let index = index(&detailed);
            for i in 0..100 {
                let other = shape(8, 60.0);
                let geo = detailed.intersects(&other);
                assert_eq!(index.meets(&other), Some(geo), "case {i}: {detailed:?} and {other:?}");
                answers[usize::from(geo)] += 1;
            }
        }
        assert!(answers.iter().all(|n| *n > 300), "both answers were tried: {answers:?}");

        let square = |x: f64, y: f64, s: f64| {
            LineString([(0.0, 0.0), (s, 0.0), (s, s), (0.0, s), (0.0, 0.0)].iter().map(|(dx, dy)| Coord { x: x + dx, y: y + dy }).collect())
        };
        let one = |p: Polygon<f64>| Geometry::MultiPolygon(MultiPolygon(vec![p]));
        let outside = one(Polygon::new(ring(0.0, 0.0, 10.0, 300), vec![square(30.0, 30.0, 10.0)]));
        let over_the_hole = one(Polygon::new(square(35.0, 35.0, 10.0), vec![]));
        assert!(!outside.intersects(&over_the_hole));
        assert_eq!(index(&outside).meets(&over_the_hole), Some(false), "only a hole outside its ring is there");
        // The other's ring lies in the hole, and its own hole, outside it, crosses the hole's edge.
        let holed = one(Polygon::new(ring(0.0, 0.0, 10.0, 300), vec![square(-4.0, -4.0, 8.0)]));
        let in_the_hole = one(Polygon::new(square(-1.0, -1.0, 2.0), vec![square(3.0, 0.0, 2.0)]));
        assert!(!holed.intersects(&in_the_hole));
        assert_eq!(index(&holed).meets(&in_the_hole), Some(false), "only holes meet");
    }

    /// Touching at one vertex, along an edge, and across a run's end.
    #[test]
    fn an_edge_index_finds_what_only_touches() {
        let comb = |y: f64| {
            let top = (0..=400).rev().map(|i| Coord { x: f64::from(i), y });
            let mut line: Vec<_> = vec![Coord { x: 0.0, y: 0.0 }, Coord { x: 400.0, y: 0.0 }];
            line.extend(top);
            line.push(Coord { x: 0.0, y: 0.0 });
            Geometry::MultiPolygon(MultiPolygon(vec![Polygon::new(LineString(line), vec![])]))
        };
        let below = comb(5.0);
        let index = index(&below);
        let square = |x: f64, y: f64, s: f64| {
            let c = |dx: f64, dy: f64| Coord { x: x + dx, y: y + dy };
            let ring = LineString(vec![c(0.0, 0.0), c(s, 0.0), c(s, s), c(0.0, s), c(0.0, 0.0)]);
            Geometry::MultiPolygon(MultiPolygon(vec![Polygon::new(ring, vec![])]))
        };
        for x in 0..400 {
            let x = f64::from(x);
            assert_eq!(index.meets(&square(x, 5.0, 1.0)), Some(true), "along an edge at {x}");
            assert_eq!(index.meets(&square(x, 5.0 + 1e-9, 1.0)), Some(false), "just above at {x}");
            let tip = LineString(vec![Coord { x, y: 5.0 }, Coord { x, y: 9.0 }]);
            assert_eq!(index.meets(&Geometry::MultiLineString(MultiLineString(vec![tip]))), Some(true), "a tip at {x}");
        }
        assert_eq!(index.meets(&square(10.0, 1.0, 2.0)), Some(true), "wholly inside");
        assert_eq!(index.meets(&square(-50.0, -50.0, 900.0)), Some(true), "wholly around");
    }

    #[test]
    fn what_an_edge_index_cant_take_is_left_to_geo() {
        let few = Geometry::MultiPolygon(MultiPolygon(vec![Polygon::new(ring(0.0, 0.0, 1.0, 20), vec![])]));
        assert!(EdgeIndex::new(&few, || Ok::<_, ()>(())).unwrap().is_none());
        let outline = Geometry::MultiPolygon(MultiPolygon(vec![Polygon::new(ring(0.0, 0.0, 1.0, 600), vec![])]));
        let index = index(&outline);
        let line = |coords: Vec<Coord<f64>>| Geometry::MultiLineString(MultiLineString(vec![LineString(coords)]));
        assert_eq!(index.meets(&Geometry::Point(geo::Point::new(0.0, 0.0))), None);
        assert_eq!(index.meets(&line(vec![Coord { x: 0.0, y: 0.0 }])), None);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(index.meets(&line(vec![Coord { x: 0.0, y: 0.0 }, Coord { x: bad, y: 0.0 }])), None, "x {bad}");
            assert_eq!(index.meets(&line(vec![Coord { x: 0.0, y: 0.0 }, Coord { x: 0.0, y: bad }])), None, "y {bad}");
        }
        let bare = Polygon::new(LineString(vec![]), vec![ring(0.0, 0.0, 1.0, 20)]);
        assert_eq!(index.meets(&Geometry::MultiPolygon(MultiPolygon(vec![bare]))), None, "a hole of nothing");
        assert_eq!(index.meets(&line(vec![])), Some(false));
        assert!(EdgeIndex::new(&outline, || Err("stopped")).is_err(), "Cancel is looked at");
    }
}

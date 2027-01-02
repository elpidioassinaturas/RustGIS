//! Simplify with Preserve Topology on a coverage (#5087): a border two polygons share is simplified
//! once, so it is the same on both sides, with no gap nor overlap.
use rustgis_analysis::{Inputs, Output, ToolResult};
use rustgis_data::raster::Crs;
use rustgis_data::{Coord, Dataset, Geometry, GeometryType, Shape, Zm};
use serde_json::json;
use std::collections::HashMap;

/// A layer in a system in meters, worked in its own plane: a tolerance is a length there.
struct Layer(Dataset);

impl Inputs for Layer {
    fn dataset(&self, name: &str) -> Option<&Dataset> {
        (name == "input").then_some(&self.0)
    }
    fn selection(&self, _: &str) -> &[usize] {
        &[]
    }
    fn work_crs(&self) -> Crs {
        self.0.held_in
    }
}

type Ring = Vec<(f64, f64)>;

fn layer(features: Vec<Vec<Ring>>) -> Layer {
    let mut ds = Dataset::new("input", GeometryType::Polygon, vec![]);
    (ds.crs, ds.held_in) = (Some(Crs::Epsg(32723)), Crs::Epsg(32723));
    for rings in features {
        let rings = rings.into_iter().map(|r| r.into_iter().map(|(x, y)| Coord::new(x, y)).collect()).collect();
        ds.push_next(Some(Geometry::Polygon(vec![rings])), vec![]);
    }
    Layer(ds)
}

/// Simplified to `tol` meters, the rings of each feature and what the run says.
fn simplify(input: &Layer, tol: f64) -> (Vec<Vec<Ring>>, ToolResult) {
    let r =
        rustgis_analysis::run("simplify", input, &json!({"input": "input", "tolerance": tol / 1000.0, "preserveTopology": true})).unwrap();
    let Output::Layer(out) = &r.output else { panic!("expected a layer") };
    let rings = (0..out.features.len())
        .map(|i| match out.features.geometry(i).as_deref() {
            Some(Geometry::Polygon(parts)) => parts.iter().flatten().map(|r| r.iter().map(|c| (c.x, c.y)).collect()).collect(),
            other => panic!("expected a polygon, got {other:?}"),
        })
        .collect();
    (rings, r)
}

fn area(ring: &Ring) -> f64 {
    ring.windows(2).map(|w| w[0].0 * w[1].1 - w[1].0 * w[0].1).sum::<f64>() / 2.0
}

/// The edges of the rings that no other ring has the other way round: a coverage's outline.
fn outline(features: &[Vec<Ring>]) -> Vec<[(f64, f64); 2]> {
    let bits = |p: (f64, f64)| (p.0.to_bits(), p.1.to_bits());
    let mut edges = HashMap::new();
    for w in features.iter().flatten().flat_map(|r| r.windows(2)) {
        if edges.remove(&(bits(w[1]), bits(w[0]))).is_none() {
            assert!(edges.insert((bits(w[0]), bits(w[1])), [w[0], w[1]]).is_none(), "{w:?} twice");
        }
    }
    edges.into_values().collect()
}

/// A ring started at its vertex `n`.
fn turned(ring: &Ring, n: usize) -> Ring {
    let open = &ring[..ring.len() - 1];
    let n = n % open.len();
    open[n..].iter().chain(&open[..n]).chain(&open[n..=n]).copied().collect()
}

/// Squares of 100 m in rows, 20 edges a side, whose inner sides wave by up to 6 m; those of the
/// outline are straight. Each ring starts at a vertex of its own.
fn coverage(n: usize) -> Vec<Vec<Ring>> {
    let wave = |along: f64, across: usize| {
        if across == 0 || across == n { 0.0 } else { 4.0 * (along * 0.37 + across as f64).sin() + 2.0 * (along * 0.09).cos() }
    };
    // The waves are still where borders cross.
    let calm = |along: f64| (along * std::f64::consts::PI / 100.0).sin().abs();
    let at = |line: usize, along: f64, upright: bool| {
        let off = line as f64 * 100.0 + wave(along, line) * calm(along);
        if upright { (off, along) } else { (along, off) }
    };
    let side = |line: usize, from: usize, upright: bool| (0..20).map(move |i| at(line, from as f64 * 100.0 + f64::from(i) * 5.0, upright));
    let mut cells = Vec::new();
    for (x, y) in (0..n * n).map(|i| (i % n, i / n)) {
        let (bottom, top) = (side(y, x, false), side(y + 1, x, false));
        let (left, right) = (side(x, y, true), side(x + 1, y, true));
        let (far_x, far_y) = (at(y + 1, (x + 1) as f64 * 100.0, false), at(x, (y + 1) as f64 * 100.0, true));
        let mut ring: Ring = bottom.chain(right).chain([far_x]).collect();
        ring.extend(top.skip(1).collect::<Vec<_>>().into_iter().rev());
        ring.push(far_y);
        ring.extend(left.collect::<Vec<_>>().into_iter().rev());
        // Halfway along a side that has a neighbour.
        let starts: Vec<usize> = [(y > 0, 10), (x + 1 < n, 30), (y + 1 < n, 50), (x > 0, 70)].iter().filter(|s| s.0).map(|s| s.1).collect();
        cells.push(vec![turned(&ring, starts[(x + y) % starts.len()])]);
    }
    cells
}

/// Each inner border goes down to a few vertices, the same on both sides: every edge but those of
/// the outline is in two rings, once each way, and the areas still add up to the whole.
#[test]
fn a_coverage_stays_free_of_gaps_and_overlaps() {
    let cells = coverage(4);
    let vertices = |c: &[Vec<Ring>]| c.iter().flatten().map(Vec::len).sum::<usize>();
    assert_eq!(vertices(&cells), 16 * 81);
    assert_eq!(outline(&cells).len(), 4 * 80, "the coverage before");
    for tol in [0.5, 3.0, 10.0, 60.0] {
        let (out, r) = simplify(&layer(cells.clone()), tol);
        for edge in outline(&out) {
            let on = |v: fn((f64, f64)) -> f64| [0.0, 400.0].iter().any(|side| edge.iter().all(|p| v(*p) == *side));
            assert!(on(|p| p.0) || on(|p| p.1), "{tol}: {edge:?} has nothing beside it");
        }
        assert!((out.iter().flatten().map(area).sum::<f64>() - 160_000.0).abs() < 1e-6, "{tol}");
        assert!(out.iter().flatten().all(|ring| ring.len() >= 4 && area(ring) > 0.0), "{tol}");
        assert!(r.messages.iter().any(|m| m.contains("of shared border simplified once")), "{tol}: {:?}", r.messages);
        assert!(r.losses.is_empty(), "{tol}: {:?}", r.losses);
        // Past the waves only the corners are left, with the vertices a ring and its neighbours start at.
        if tol == 10.0 {
            assert!(vertices(&out) <= 16 * 10, "{}", vertices(&out));
        }
    }
}

/// A border whose simplified edge would sweep over a polygon beside it gets its vertex back on both
/// sides, and only there. The island and its hole, smaller than the tolerance, keep three corners.
#[test]
fn a_vertex_put_back_on_a_border_is_put_back_on_both_sides() {
    let left = vec![
        (0.0, 0.0),
        (50.0, 0.0),
        (50.0, 20.0),
        (58.0, 30.0),
        (50.0, 40.0),
        (50.0, 60.0),
        (46.0, 80.0),
        (50.0, 100.0),
        (0.0, 100.0),
        (0.0, 0.0),
    ];
    let right = vec![
        (100.0, 0.0),
        (100.0, 100.0),
        (50.0, 100.0),
        (46.0, 80.0),
        (50.0, 60.0),
        (50.0, 40.0),
        (58.0, 30.0),
        (50.0, 20.0),
        (50.0, 0.0),
        (100.0, 0.0),
    ];
    // In a hole of the left one, in the bulge.
    let island = vec![(51.0, 29.0), (54.0, 30.0), (51.0, 31.0), (51.0, 29.0)];
    let hole: Ring = island.iter().rev().copied().collect();
    let (out, r) = simplify(&layer(vec![vec![left, hole], vec![right], vec![island.clone()]]), 9.0);
    let border = |ring: &Ring| ring.iter().copied().filter(|p| (40.0..60.0).contains(&p.0)).collect::<Vec<_>>();
    let mut other = border(&out[1][0]);
    other.reverse();
    assert_eq!(border(&out[0][0]), other);
    assert!(other.contains(&(58.0, 30.0)) && !other.contains(&(46.0, 80.0)), "{other:?}");
    assert_eq!(out[2], [island]);
    assert!(r.losses.is_empty(), "{:?}", r.losses);
    assert!(r.messages.iter().any(|m| m.contains("vertex(es) kept") && m.contains("(3 feature(s))")), "{:?}", r.messages);
}

/// A lobe that touches its own ring at a corner, smaller than the tolerance, doesn't become a spike,
/// nor does the hole around it.
#[test]
fn a_lobe_at_a_corner_keeps_three_corners() {
    let ring: Ring = [(0, 0), (100, 0), (100, 100), (110, 100), (110, 110), (100, 110), (100, 100), (0, 100), (0, 0)]
        .map(|(x, y)| (x.into(), y.into()))
        .into();
    let outer = vec![(-50.0, -50.0), (200.0, -50.0), (200.0, 200.0), (-50.0, 200.0), (-50.0, -50.0)];
    let around = vec![outer, ring.iter().rev().copied().collect()];
    for tol in [12.0, 15.0] {
        let (out, _) = simplify(&layer(vec![vec![ring.clone()], around.clone()]), tol);
        assert!(area(&out[0][0]) >= 10_050.0, "{tol}: {:?}", out[0][0]);
        assert_eq!(out[1][1].iter().rev().copied().collect::<Ring>(), out[0][0], "{tol}");
    }
}

/// Nor does a long one, thinner than the tolerance, at a corner no other polygon has: beside one, or
/// alone.
#[test]
fn a_lobe_at_a_corner_of_its_own_keeps_three_corners() {
    let ring: Ring =
        [(0, 0), (100, 0), (100, 100), (200, 96), (200, 104), (100, 100), (0, 100), (0, 0)].map(|(x, y)| (x.into(), y.into())).into();
    let beside = vec![vec![(0.0, 0.0), (0.0, 100.0), (-100.0, 100.0), (-100.0, 0.0), (0.0, 0.0)]];
    for features in [vec![vec![ring.clone()], beside], vec![vec![ring.clone()]]] {
        let n = features.len();
        let (out, r) = simplify(&layer(features), 12.0);
        assert_eq!(out[0][0], ring, "{n}");
        assert!(r.losses.is_empty(), "{n}: {:?}", r.losses);
    }
}

/// A vertex twice in a row isn't a place the ring comes back to: both go, as without a neighbour.
#[test]
fn a_vertex_twice_in_a_row_is_no_corner() {
    let ring: Ring = [(0, 0), (50, 1), (50, 1), (100, 0), (100, 100), (0, 100), (0, 0)].map(|(x, y)| (x.into(), y.into())).into();
    let (out, _) = simplify(&layer(vec![vec![ring]]), 5.0);
    assert_eq!(out[0][0], [(0.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 100.0), (0.0, 0.0)]);
}

/// A polygon that fills another's hole, its ring started elsewhere, is simplified with it, and the
/// vertices kept keep each side's own heights.
#[test]
fn a_hole_and_what_fills_it_stay_the_same_ring() {
    let ring: Ring = (0..=60)
        .map(|i| f64::from(i % 60) * std::f64::consts::TAU / 60.0)
        .map(|a| (100.0 + (30.0 + 2.0 * (a * 9.0).sin()) * a.cos(), 100.0 + (30.0 + 2.0 * (a * 9.0).sin()) * a.sin()))
        .collect();
    let hole: Ring = turned(&ring, 23).into_iter().rev().collect();
    let outer = vec![(0.0, 0.0), (200.0, 0.0), (200.0, 200.0), (0.0, 200.0), (0.0, 0.0)];
    let mut input = layer(vec![vec![outer, hole]]);
    let filling = Geometry::Polygon(vec![vec![ring.iter().map(|&(x, y)| Coord::new(x, y)).collect()]]);
    let heights: Vec<f64> = (0..=60).map(f64::from).collect();
    input.0.push_next_shape(Shape::with_zm(filling, Zm::new(Some(heights), None).unwrap()).ok(), vec![]);
    let (out, r) = simplify(&input, 5.0);
    let places = |ring: &Ring| {
        let mut p: Vec<_> = ring[1..].iter().map(|p| (p.0.to_bits(), p.1.to_bits())).collect();
        p.sort_unstable();
        p
    };
    assert_eq!(places(&out[0][1]), places(&out[1][0]));
    assert!((4..30).contains(&out[1][0].len()), "{:?}", out[1][0]);
    let Output::Layer(ds) = &r.output else { panic!("expected a layer") };
    let zm = ds.features.zm(1).unwrap();
    let of: Vec<f64> = out[1][0]
        .iter()
        .enumerate()
        .map(|(n, p)| if n > 0 && *p == ring[0] { 60 } else { ring.iter().position(|q| q == p).unwrap() } as f64)
        .collect();
    assert_eq!(zm.z().unwrap(), of);
}

/// A neighbour left as it is, with a coordinate missing, keeps the whole border on both sides.
#[test]
fn a_border_with_a_polygon_left_as_it_is_stays() {
    let left = vec![(0.0, 0.0), (50.0, 0.0), (51.0, 50.0), (50.0, 100.0), (0.0, 100.0), (0.0, 0.0)];
    let right = vec![(50.0, 0.0), (100.0, 0.0), (f64::NAN, 50.0), (100.0, 100.0), (50.0, 100.0), (51.0, 50.0), (50.0, 0.0)];
    let (out, _) = simplify(&layer(vec![vec![left.clone()], vec![right]]), 9.0);
    assert_eq!(out[0], [left]);
    assert_eq!(out[1][0].len(), 7);
}

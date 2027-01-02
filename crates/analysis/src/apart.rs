//! Simplify's Preserve Topology (#4522). Douglas–Peucker takes each ring on its own, so a
//! simplified segment can cross another ring, or sweep over one so that a part, a hole or a
//! neighbouring feature ends up inside another. Here the vertices it took away are put back, one
//! at a time, where a simplified segment would do that: the vertex farthest from the segment, as
//! JTS's TopologyPreservingSimplifier does, until no segment does. A border two rings share is
//! simplified once, as an arc between the places where borders meet ([`simplify_arcs`]), and a
//! vertex put back on it is put back in every ring that has it, so both sides stay the same.
//! Everything is in the analysis plane; what is kept is said as a mask over each ring's vertices.
//! Each ring has a tree of boxes over its vertices ([`boxes_of`]), so a simplified segment is
//! checked against what is near it rather than against every kept vertex.

use geo::kernels::{Kernel, Orientation, RobustKernel};
use geo::{Coord, MultiPolygon};
use std::collections::HashMap;

/// The edges of a run at the bottom of a ring's index ([`boxes_of`]), and the most kept vertices a
/// longer run has for them to be walked one by one rather than halved again ([`Swept::blocked`]).
const LEAF: usize = 16;

/// Why keeping the rings apart stopped before it was done.
#[derive(Debug, PartialEq)]
pub(crate) enum Halt {
    /// The work allowed ran out.
    Work,
    /// The run was cancelled.
    Cancelled,
    /// Not enough memory for what it holds.
    Memory,
}

/// The work keeping rings apart may still do (vertices and boxes looked at), looking at the cancel
/// flag as it goes.
pub(crate) struct Budget {
    left: usize,
    pace: crate::control::Pace,
}

impl Budget {
    pub(crate) fn new(left: usize) -> Budget {
        Budget { left, pace: crate::control::Pace::default() }
    }

    pub(crate) fn spend(&mut self, n: usize) -> Result<(), Halt> {
        self.left = self.left.checked_sub(n).ok_or(Halt::Work)?;
        if self.pace.stop(n) { Err(Halt::Cancelled) } else { Ok(()) }
    }
}

/// A ring's vertices before simplifying, which of them are kept, and the boxes around them.
#[derive(Clone, Debug)]
struct Ring {
    at: Vec<Coord<f64>>,
    keep: Vec<bool>,
    /// The indices kept, in order.
    kept: Vec<usize>,
    /// The boxes around its vertices by halves ([`boxes_of`]), the first around them all. Putting
    /// a vertex back changes none of them.
    boxes: Vec<[f64; 4]>,
}

impl Ring {
    fn new(at: Vec<Coord<f64>>, keep: Vec<bool>) -> Result<Ring, Halt> {
        let boxes = boxes_of(&at)?;
        let mut ring = Ring { at, keep, kept: Vec::new(), boxes };
        ring.rebuild_kept()?;
        Ok(ring)
    }

    /// Lists the indices kept again, from the mask, in one pass.
    fn rebuild_kept(&mut self) -> Result<(), Halt> {
        let count = self.keep.iter().filter(|k| **k).count();
        self.kept.clear();
        self.kept.try_reserve_exact(count).map_err(|_| Halt::Memory)?;
        self.kept.extend(self.keep.iter().enumerate().filter(|(_, k)| **k).map(|(i, _)| i));
        Ok(())
    }

    /// Keeps vertex `k`; whether it wasn't.
    fn put_back(&mut self, k: usize) -> bool {
        let Some(slot) = self.keep.get_mut(k).filter(|slot| !**slot) else { return false };
        *slot = true;
        let at = self.kept.partition_point(|&i| i < k);
        self.kept.insert(at, k);
        true
    }
}

/// A polygon feature's rings (each part's exterior, then its holes), before simplifying, with what
/// is kept of them.
#[derive(Clone, Debug)]
pub(crate) struct Shape {
    rings: Vec<Ring>,
    /// How many rings each part has, its exterior first.
    parts: Vec<usize>,
    /// The box around its vertices: min x, min y, max x, max y.
    pub(crate) bbox: [f64; 4],
}

/// A copy of `src`, or [`Halt::Memory`] when there isn't room for it.
fn try_copy<T: Clone>(src: &[T]) -> Result<Vec<T>, Halt> {
    let mut v = Vec::new();
    v.try_reserve_exact(src.len()).map_err(|_| Halt::Memory)?;
    v.extend_from_slice(src);
    Ok(v)
}

/// `n` copies of `value`, or [`Halt::Memory`] when there isn't room for them.
fn try_filled<T: Clone>(n: usize, value: T) -> Result<Vec<T>, Halt> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| Halt::Memory)?;
    v.resize(n, value);
    Ok(v)
}

/// The same coordinate but for its round trip through longitude/latitude and back (about 1e-9 of
/// a plane unit near the equator, a relative 1e-15 or so further out): far less apart than two
/// vertices of a ring.
fn same(a: Coord<f64>, b: Coord<f64>) -> bool {
    let near = |x: f64, y: f64| (x - y).abs() <= (1e-11 * x.abs().max(y.abs())).max(1e-6);
    near(a.x, b.x) && near(a.y, b.y)
}

/// The box around `coords`; NaN coordinates are passed over.
fn bbox_of(coords: &[Coord<f64>]) -> [f64; 4] {
    coords.iter().fold([f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY], |b, c| {
        [b[0].min(c.x), b[1].min(c.y), b[2].max(c.x), b[3].max(c.y)]
    })
}

/// The box around both.
fn union(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

/// The boxes around `at` by halves: box 0 around it all, and box `n`'s halves at `2n + 1` and
/// `2n + 2`, down to runs of at most [`LEAF`] edges. Two halves share the vertex between them, so
/// an edge between two vertices of a run lies in its box.
fn boxes_of(at: &[Coord<f64>]) -> Result<Vec<[f64; 4]>, Halt> {
    let bottom = at.len().saturating_sub(1).div_ceil(LEAF).next_power_of_two();
    let mut boxes = try_filled(2 * bottom - 1, bbox_of(&[]))?;
    fill_boxes(&mut boxes, 0, at);
    Ok(boxes)
}

/// Sets box `node` of `boxes`, and those of its halves, to the boxes around `run`; returns it.
fn fill_boxes(boxes: &mut [[f64; 4]], node: usize, run: &[Coord<f64>]) -> [f64; 4] {
    let edges = run.len().saturating_sub(1);
    let around = match (run.get(..=edges / 2), run.get(edges / 2..)) {
        (Some(low), Some(high)) if edges > LEAF => union(fill_boxes(boxes, 2 * node + 1, low), fill_boxes(boxes, 2 * node + 2, high)),
        _ => bbox_of(run),
    };
    if let Some(slot) = boxes.get_mut(node) {
        *slot = around;
    }
    around
}

/// Whether two boxes share a point.
pub(crate) fn touch(a: [f64; 4], b: [f64; 4]) -> bool {
    a[0] <= b[2] && b[0] <= a[2] && a[1] <= b[3] && b[1] <= a[3]
}

fn rings_of(m: &MultiPolygon<f64>) -> impl Iterator<Item = &geo::LineString<f64>> {
    m.0.iter().flat_map(|p| std::iter::once(p.exterior()).chain(p.interiors()))
}

fn parts_of(m: &MultiPolygon<f64>) -> Vec<usize> {
    m.0.iter().map(|p| 1 + p.interiors().len()).collect()
}

impl Shape {
    /// `before` with every vertex kept; [`Halt::Memory`] when there isn't room for its copy.
    pub(crate) fn whole(before: &MultiPolygon<f64>) -> Result<Shape, Halt> {
        let mut rings = Vec::new();
        rings.try_reserve_exact(rings_of(before).count()).map_err(|_| Halt::Memory)?;
        for r in rings_of(before) {
            rings.push(Ring::new(try_copy(&r.0)?, try_filled(r.0.len(), true)?)?);
        }
        Ok(Shape::from_rings(rings, parts_of(before)))
    }

    /// `after` as `before` with vertices taken away, ring by ring; `None` when it isn't (a part or
    /// ring more or less, or a vertex not among its ring's before, in order). Each vertex of
    /// `after` is its ring's vertex at the same place, the exact one where a vertex a hair away
    /// comes first (a closing vertex after one 1e-7 from it). [`Halt::Memory`] when there isn't
    /// room for its copy.
    pub(crate) fn new(before: &MultiPolygon<f64>, after: &MultiPolygon<f64>) -> Result<Option<Shape>, Halt> {
        if before.0.len() != after.0.len() || before.0.iter().zip(&after.0).any(|(b, a)| b.interiors().len() != a.interiors().len()) {
            return Ok(None);
        }
        let mut rings = Vec::new();
        rings.try_reserve_exact(rings_of(before).count()).map_err(|_| Halt::Memory)?;
        for (rb, ra) in rings_of(before).zip(rings_of(after)) {
            let mut keep = try_filled(rb.0.len(), false)?;
            let mut next = 0;
            for c in &ra.0 {
                let near = |i: &usize| rb.0.get(*i).is_some_and(|b| same(*b, *c));
                let Some(first) = (next..rb.0.len()).find(near) else { return Ok(None) };
                let i = (first..rb.0.len()).take_while(near).find(|&i| rb.0.get(i) == Some(c)).unwrap_or(first);
                if let Some(k) = keep.get_mut(i) {
                    *k = true;
                }
                next = i + 1;
            }
            rings.push(Ring::new(try_copy(&rb.0)?, keep)?);
        }
        Ok(Some(Shape::from_rings(rings, parts_of(before))))
    }

    /// `before` with only its vertices `at` kept: their places, in order, among those of its rings as
    /// stored, whose lengths are `lens`. A ring stored open is closed in `before` by a last vertex
    /// more, its first's place given again. Unlike [`Shape::new`] it tells apart two vertices at one
    /// place, whose heights may differ. `None` when `at` isn't its vertices in order.
    /// [`Halt::Memory`] when there isn't room for its copy.
    pub(crate) fn kept(before: &MultiPolygon<f64>, lens: impl Iterator<Item = usize>, at: &[usize]) -> Result<Option<Shape>, Halt> {
        let mut rings = Vec::new();
        rings.try_reserve_exact(rings_of(before).count()).map_err(|_| Halt::Memory)?;
        let (mut at, mut start) = (at.iter().copied().peekable(), 0usize);
        for (rb, len) in rings_of(before).zip(lens) {
            let mut keep = try_filled(rb.0.len(), false)?;
            let mut any = false;
            while let Some(i) = at.next_if(|i| (start..start + len).contains(i)) {
                let own = i - start;
                let Some(k) = keep.get_mut(if any && own == 0 { len } else { own }) else { return Ok(None) };
                *k = true;
                any = true;
            }
            start += len;
            rings.push(Ring::new(try_copy(&rb.0)?, keep)?);
        }
        Ok(at.next().is_none().then(|| Shape::from_rings(rings, parts_of(before))))
    }

    fn from_rings(rings: Vec<Ring>, parts: Vec<usize>) -> Shape {
        let bbox = rings.iter().filter_map(|r| r.boxes.first()).fold(bbox_of(&[]), |b, &r| union(b, r));
        Shape { rings, parts, bbox }
    }

    /// The rings as kept, in the analysis plane.
    pub(crate) fn kept_plane(&self) -> MultiPolygon<f64> {
        let mut rings = self.rings.iter().map(|r| geo::LineString::new(r.kept.iter().filter_map(|&i| r.at.get(i).copied()).collect()));
        MultiPolygon::new(
            self.parts
                .iter()
                .map(|&n| {
                    let mut part = rings.by_ref().take(n);
                    let outer = part.next().unwrap_or_else(|| geo::LineString::new(Vec::new()));
                    geo::Polygon::new(outer, part.collect())
                })
                .collect(),
        )
    }

    /// Which vertices of each ring are kept, ring by ring: each part's exterior, then its holes.
    pub(crate) fn masks(&self) -> impl Iterator<Item = &[bool]> {
        self.rings.iter().map(|r| r.keep.as_slice())
    }

    /// The vertices it has before simplifying.
    pub(crate) fn vertices(&self) -> usize {
        self.rings.iter().map(|r| r.at.len()).sum()
    }
}

/// A coordinate's bits, to find the same place in another ring.
fn key(c: Coord<f64>) -> (u64, u64) {
    // -0.0 and 0.0 are the same place.
    ((c.x + 0.0).to_bits(), (c.y + 0.0).to_bits())
}

/// A vertex of a shape's ring: the shape's place among the shapes, the ring's and its own. A ring's
/// closing vertex isn't given: it is its first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Visit {
    shape: u32,
    ring: u32,
    at: u32,
}

impl Visit {
    fn new(shape: usize, ring: usize, at: usize) -> Result<Visit, Halt> {
        let small = |n: usize| u32::try_from(n).map_err(|_| Halt::Memory);
        Ok(Visit { shape: small(shape)?, ring: small(ring)?, at: small(at)? })
    }

    fn ring(self, shapes: &[Option<Shape>]) -> Option<&Ring> {
        shapes.get(self.shape as usize)?.as_ref()?.rings.get(self.ring as usize)
    }

    fn ring_mut(self, shapes: &mut [Option<Shape>]) -> Option<&mut Ring> {
        shapes.get_mut(self.shape as usize)?.as_mut()?.rings.get_mut(self.ring as usize)
    }
}

/// A place two rings or more have a vertex at, or one ring comes back to.
#[derive(Clone, Copy, Debug)]
struct Place {
    /// Its vertices' run in [`Places::visits`].
    from: usize,
    len: usize,
    /// Kept in every ring that has it, an arc's end: borders meet there, a ring starts there or
    /// passes it twice, or a shape there is kept whole.
    node: bool,
    /// The arc it is in is simplified.
    done: bool,
}

/// The places two rings or more have a vertex at, or one ring comes back to.
#[derive(Default)]
pub(crate) struct Places {
    at: HashMap<(u64, u64), Place>,
    visits: Vec<Visit>,
}

/// A ring's vertices but the one that closes it.
fn open(ring: &Ring) -> &[Coord<f64>] {
    ring.at.split_last().map_or(&[], |(_, open)| open)
}

impl Places {
    /// The places the shapes share, and those a ring comes back to, where a lobe of it starts. A
    /// shape of `whole` keeps all its vertices, and so do its neighbours along it. Holds up to about
    /// 100 bytes a vertex while they are counted, then as much for each place found and 12 bytes for
    /// each vertex at one.
    pub(crate) fn new(shapes: &[Option<Shape>], whole: &[bool], budget: &mut Budget) -> Result<Places, Halt> {
        let total: usize = shapes.iter().flatten().map(Shape::vertices).sum();
        let mut at: HashMap<(u64, u64), Place> = HashMap::new();
        at.try_reserve(total).map_err(|_| Halt::Memory)?;
        let rings = || {
            shapes
                .iter()
                .enumerate()
                .flat_map(|(s, shape)| shape.iter().flat_map(move |p| p.rings.iter().enumerate().map(move |(r, ring)| (s, r, ring))))
        };
        for (n, (_, _, ring)) in rings().enumerate() {
            budget.spend(ring.at.len())?;
            let mut last = None;
            for c in open(ring).iter().map(|c| key(*c)) {
                // Until they are all counted, `from` is the first ring there, and `node` whether
                // another has come, or the same one again: not by a vertex right after its double.
                let p = at.entry(c).or_insert(Place { from: n, len: 0, node: false, done: false });
                p.node |= p.from != n || p.len > 0 && last != Some(c);
                p.len += 1;
                last = Some(c);
            }
        }
        // In a map of their own: one keeps its room as entries leave it.
        let all = at;
        let mut at: HashMap<(u64, u64), Place> = HashMap::new();
        at.try_reserve(all.values().filter(|p| p.node).count()).map_err(|_| Halt::Memory)?;
        at.extend(all.into_iter().filter(|(_, p)| p.node));
        let mut count = 0;
        for p in at.values_mut() {
            (p.from, count, p.len) = (count, count + p.len, 0);
        }
        let mut visits = try_filled(count, Visit { shape: 0, ring: 0, at: 0 })?;
        for (s, r, ring) in rings() {
            budget.spend(ring.at.len())?;
            for (i, c) in open(ring).iter().enumerate() {
                let Some(p) = at.get_mut(&key(*c)) else { continue };
                if let Some(slot) = visits.get_mut(p.from + p.len) {
                    *slot = Visit::new(s, r, i)?;
                }
                p.len += 1;
            }
        }
        let mut places = Places { at, visits };
        for place in places.at.values_mut() {
            budget.spend(place.len)?;
            let here = places.visits.get(place.from..place.from + place.len).unwrap_or_default();
            place.node = is_node(here, shapes, whole);
        }
        Ok(places)
    }

    fn of(&self, c: Coord<f64>) -> Option<&Place> {
        self.at.get(&key(c))
    }

    /// The vertices at `c`'s place, where there are two or more.
    fn visits(&self, c: Coord<f64>) -> &[Visit] {
        self.of(c).and_then(|p| self.visits.get(p.from..p.from + p.len)).unwrap_or_default()
    }
}

/// Whether the vertices `here`, at one place, aren't all between the same two places, each in a
/// ring of its own: where borders meet or end. A ring's first vertex, where it is cut open, and a
/// place of a shape kept whole are taken as such ends too.
fn is_node(here: &[Visit], shapes: &[Option<Shape>], whole: &[bool]) -> bool {
    let mut first = None;
    for (n, v) in here.iter().enumerate() {
        let Some(ring) = v.ring(shapes) else { return true };
        let at = v.at as usize;
        let Some(before) = at.checked_sub(1) else { return true };
        // The vertices of one ring are found in order, so a ring passing twice is next to itself.
        let twice = n.checked_sub(1).and_then(|m| here.get(m)).is_some_and(|w| (w.shape, w.ring) == (v.shape, v.ring));
        let (Some(a), Some(b)) = (ring.at.get(before), ring.at.get(at + 1)) else { return true };
        let sides = (key(*a).min(key(*b)), key(*a).max(key(*b)));
        if twice || whole.get(v.shape as usize) == Some(&true) || *first.get_or_insert(sides) != sides {
            return true;
        }
    }
    false
}

/// A run of vertices simplified: the places in it of those kept, its ends among them, and whether
/// the work it may take ran out.
pub(crate) type Run = (Vec<usize>, bool);

/// What [`simplify_arcs`] did.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Arcs {
    /// The stretches two rings or more share that lost vertices, each simplified once.
    pub(crate) shared: usize,
    /// For each shape, whether its rings were cut in arcs, and then whether the work ran out.
    pub(crate) cut: Vec<Option<bool>>,
}

/// Simplifies the rings that share places with another ring, or come back to one, again, as arcs:
/// each stretch of a ring between two nodes ([`Place::node`]), by `simplify`, and a border shared
/// once for all the rings that have it, which then keep the same vertices. A ring without such a
/// place stays as it is, and so do the shapes of `whole`.
pub(crate) fn simplify_arcs(
    shapes: &mut [Option<Shape>],
    places: &mut Places,
    whole: &[bool],
    budget: &mut Budget,
    mut simplify: impl FnMut(&[Coord<f64>]) -> Result<Run, Halt>,
) -> Result<Arcs, Halt> {
    let mut arcs = Arcs { shared: 0, cut: vec![None; shapes.len()] };
    if places.at.is_empty() {
        return Ok(arcs);
    }
    for s in 0..shapes.len() {
        if whole.get(s) == Some(&true) {
            continue;
        }
        for r in 0..shapes.get(s).and_then(Option::as_ref).map_or(0, |p| p.rings.len()) {
            let Some(ring) = shapes.get(s).and_then(|p| p.as_ref()?.rings.get(r)) else { continue };
            budget.spend(ring.at.len())?;
            if !open(ring).iter().any(|c| places.of(*c).is_some()) {
                continue;
            }
            let last = ring.at.len() - 1;
            let node = |i: &usize| *i == 0 || *i == last || ring.at.get(*i).and_then(|c| places.of(*c)).is_some_and(|p| p.node);
            let ends: Vec<usize> = (0..=last).filter(node).collect();
            let mut capped = false;
            for end in ends.windows(2) {
                let (a, b) = (end[0], end[1]);
                let Some(ring) = shapes.get(s).and_then(|p| p.as_ref()?.rings.get(r)) else { continue };
                let (Some(run), Some(&next)) = (ring.at.get(a..=b), ring.at.get(a + 1)) else { continue };
                // A stretch is shared whole or not at all: past a node, its vertices are between the
                // same two places in each ring that has them.
                let shared = b > a + 1 && places.of(next).is_some();
                if b == a + 1 || shared && places.of(next).is_some_and(|p| p.done) {
                    continue;
                }
                budget.spend(run.len())?;
                let run = try_copy(run)?;
                let (kept, out) = simplify(&run)?;
                capped |= out;
                if shared && out {
                    // The others that have it keep as many.
                    for v in places.visits(next) {
                        arcs.cut.get_mut(v.shape as usize).into_iter().for_each(|cut| *cut = Some(true));
                    }
                }
                let mut keep = try_filled(run.len(), false)?;
                kept.iter().for_each(|&i| keep.get_mut(i).into_iter().for_each(|k| *k = true));
                for (i, (&c, &keep)) in run.iter().zip(&keep).enumerate().take(b - a).skip(1) {
                    if let Some(place) = places.at.get_mut(&key(c)) {
                        place.done = true;
                        for &v in places.visits.get(place.from..place.from + place.len).unwrap_or_default() {
                            if let Some(k) = v.ring_mut(shapes).and_then(|ring| ring.keep.get_mut(v.at as usize)) {
                                *k = keep;
                            }
                        }
                    } else if let Some(k) =
                        shapes.get_mut(s).and_then(|p| p.as_mut()?.rings.get_mut(r)).and_then(|ring| ring.keep.get_mut(a + i))
                    {
                        *k = keep;
                    }
                }
                arcs.shared += usize::from(shared && keep.contains(&false));
            }
            if let Some(cut) = arcs.cut.get_mut(s) {
                *cut = Some(capped || *cut == Some(true));
            }
            // Its ends are kept, in the other rings as they come to them.
            if let Some(ring) = shapes.get_mut(s).and_then(|p| p.as_mut()?.rings.get_mut(r)) {
                ends.iter().for_each(|&i| ring.keep.get_mut(i).into_iter().for_each(|k| *k = true));
            }
        }
    }
    for shape in shapes.iter_mut().flatten() {
        for ring in &mut shape.rings {
            ring.rebuild_kept()?;
        }
    }
    Ok(arcs)
}

/// Keeps vertex `k` of ring `r` of shape `s`, and those at its place in the other rings that have
/// it. Counts each in `added`, and gives the shapes with one more.
fn put_back(
    shapes: &mut [Option<Shape>],
    places: &Places,
    (s, r, k): (usize, usize, usize),
    added: &mut [usize],
) -> Result<Vec<usize>, Halt> {
    let Some(&c) = shapes.get(s).and_then(|p| p.as_ref()?.rings.get(r)?.at.get(k)) else { return Ok(Vec::new()) };
    let own = [Visit::new(s, r, k)?];
    let all = places.visits(c);
    let mut more = Vec::new();
    for v in if all.is_empty() { &own } else { all } {
        if v.ring_mut(shapes).is_some_and(|ring| ring.put_back(v.at as usize)) {
            let shape = v.shape as usize;
            added.get_mut(shape).into_iter().for_each(|n| *n += 1);
            more.push(shape);
        }
    }
    Ok(more)
}

/// The loops ring `ring` makes, as the places of their vertices in it: from a place that it passes
/// again to where it does, without the loops inside that one. The last
/// is the ring from its first vertex to the one that closes it.
fn loops(ring: &Ring, places: &Places) -> Result<Vec<Vec<usize>>, Halt> {
    let mut found = Vec::new();
    let mut way: Vec<usize> = Vec::new();
    way.try_reserve_exact(ring.at.len()).map_err(|_| Halt::Memory)?;
    let mut passed: HashMap<(u64, u64), usize> = HashMap::new();
    for (i, &c) in ring.at.iter().enumerate() {
        if i > 0 && i + 1 < ring.at.len() && !places.of(c).is_some_and(|p| p.node) {
            way.push(i);
            continue;
        }
        let Some(&from) = passed.get(&key(c)) else {
            passed.try_reserve(1).map_err(|_| Halt::Memory)?;
            passed.insert(key(c), way.len());
            way.push(i);
            continue;
        };
        let mut lap = try_copy(way.get(from..).unwrap_or_default())?;
        way.truncate(from + 1);
        for k in lap.iter().skip(1).filter_map(|&k| ring.at.get(k)) {
            passed.remove(&key(*k));
        }
        lap.try_reserve_exact(1).map_err(|_| Halt::Memory)?;
        lap.push(i);
        found.push(lap);
    }
    Ok(found)
}

/// Puts back vertices of the shapes with a ring cut in arcs ([`simplify_arcs`]), for each of a
/// ring's [`loops`] left with fewer than three corners not in one line: the vertex farthest from
/// the line its others are on, as Simplify keeps three of any ring. One all in one line gets all of
/// its vertices.
pub(crate) fn keep_corners(
    shapes: &mut [Option<Shape>],
    places: &Places,
    arcs: &Arcs,
    added: &mut [usize],
    budget: &mut Budget,
) -> Result<(), Halt> {
    for s in (0..shapes.len()).filter(|&s| arcs.cut.get(s).is_some_and(Option::is_some)) {
        for r in 0..shapes.get(s).and_then(Option::as_ref).map_or(0, |p| p.rings.len()) {
            let Some(ring) = shapes.get(s).and_then(|p| p.as_ref()?.rings.get(r)) else { continue };
            budget.spend(ring.at.len())?;
            for lap in loops(ring, places)? {
                while let Some(ring) = shapes.get(s).and_then(|p| p.as_ref()?.rings.get(r)) {
                    budget.spend(lap.len())?;
                    let kept = |i: &usize| ring.keep.get(*i) == Some(&true);
                    let corners = || lap.iter().filter(|i| kept(i)).filter_map(|&i| ring.at.get(i).copied());
                    let Some(p) = corners().next() else { break };
                    let q = corners().max_by(|a, b| apart(p, *a).total_cmp(&apart(p, *b))).unwrap_or(p);
                    if corners().any(|c| orient(p, q, c) != Orientation::Collinear) {
                        break;
                    }
                    // From the place they are all at, or the line they are on.
                    let off =
                        |c: Coord<f64>| if p == q { apart(p, c) } else { ((q.x - p.x) * (c.y - p.y) - (q.y - p.y) * (c.x - p.x)).abs() };
                    let far = lap.iter().filter_map(|&i| Some((i, off(*ring.at.get(i)?)))).max_by(|a, b| a.1.total_cmp(&b.1));
                    let back: Vec<usize> = match far {
                        Some((k, d)) if d > 0.0 && !kept(&k) => vec![k],
                        _ => lap.iter().copied().filter(|i| !kept(i)).collect(),
                    };
                    let all = back.len() != 1;
                    for k in back {
                        put_back(shapes, places, (s, r, k), added)?;
                    }
                    if all {
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

/// How far `a` is from `b`.
fn apart(a: Coord<f64>, b: Coord<f64>) -> f64 {
    (a.x - b.x).hypot(a.y - b.y)
}

/// Which side of the line through `a` and `b` `c` is on, exactly (`RobustKernel::orient2d`: J. R.
/// Shewchuk's adaptive precision predicate), where a plain determinant rounds to 0 for large
/// coordinates.
fn orient(a: Coord<f64>, b: Coord<f64>, c: Coord<f64>) -> Orientation {
    RobustKernel::orient2d(a, b, c)
}

/// Whether `c`, on the line through `a` and `b`, is between them.
fn between(a: Coord<f64>, b: Coord<f64>, c: Coord<f64>) -> bool {
    c.x >= a.x.min(b.x) && c.x <= a.x.max(b.x) && c.y >= a.y.min(b.y) && c.y <= a.y.max(b.y)
}

/// Whether segment `pq` crosses `rs`, or `r` or `s` lies on it other than at `p` or `q`. Where `p`
/// or `q` lies on `rs`, it was there before simplifying (they are kept vertices): not counted.
fn meets(p: Coord<f64>, q: Coord<f64>, r: Coord<f64>, s: Coord<f64>) -> bool {
    let (d1, d2, d3, d4) = (orient(r, s, p), orient(r, s, q), orient(p, q, r), orient(p, q, s));
    let opposite = |a: Orientation, b: Orientation| {
        matches!((a, b), (Orientation::Clockwise, Orientation::CounterClockwise) | (Orientation::CounterClockwise, Orientation::Clockwise))
    };
    if opposite(d1, d2) && opposite(d3, d4) {
        return true;
    }
    let on = |d: Orientation, c: Coord<f64>| d == Orientation::Collinear && c != p && c != q && between(p, q, c);
    on(d3, r) || on(d4, s)
}

/// Whether `c` is inside the polygon `poly` (closed back to its first vertex) or on its edge.
fn inside_or_on(poly: &[Coord<f64>], c: Coord<f64>) -> bool {
    let mut inside = false;
    for (i, &p) in poly.iter().enumerate() {
        let q = poly[(i + 1) % poly.len()];
        if orient(p, q, c) == Orientation::Collinear && between(p, q, c) {
            return true;
        }
        if (p.y > c.y) != (q.y > c.y) && c.x < p.x + (c.y - p.y) * (q.x - p.x) / (q.y - p.y) {
            inside = !inside;
        }
    }
    inside
}

/// A simplified segment from `p` to `q`, and what it took the place of.
struct Swept<'a> {
    p: Coord<f64>,
    q: Coord<f64>,
    /// The vertices from `p` to `q` before simplifying.
    at: &'a [Coord<f64>],
    /// The box around them.
    reach: [f64; 4],
}

impl Swept<'_> {
    /// Whether it sweeps over `c`: one inside, or on the edge of, its vertices closed by the segment.
    fn covers(&self, c: Coord<f64>, budget: &mut Budget) -> Result<bool, Halt> {
        if c == self.p || c == self.q || !touch(self.reach, [c.x, c.y, c.x, c.y]) {
            return Ok(false);
        }
        budget.spend(self.at.len())?;
        Ok(inside_or_on(self.at, c))
    }

    /// Whether it crosses the segment of `ring` from vertex `i` to vertex `j`, unless that is
    /// `own`, the simplified segment itself.
    fn crosses(&self, ring: &Ring, own: Option<(usize, usize)>, i: usize, j: usize) -> bool {
        let (Some(&d), Some(&c)) = (ring.at.get(i), ring.at.get(j)) else { return false };
        own != Some((i, j)) && touch(self.reach, bbox_of(&[d, c])) && meets(self.p, self.q, d, c)
    }

    /// Whether it crosses a kept segment of `ring` between its vertices `lo` and `hi`, or sweeps
    /// over a kept vertex there. `node` is the box around that run ([`boxes_of`]): a run whose box
    /// is out of reach isn't looked into.
    fn blocked(
        &self,
        ring: &Ring,
        own: Option<(usize, usize)>,
        node: usize,
        (lo, hi): (usize, usize),
        budget: &mut Budget,
    ) -> Result<bool, Halt> {
        budget.spend(1)?;
        if !ring.boxes.get(node).is_some_and(|&b| touch(b, self.reach)) {
            return Ok(false);
        }
        let from = ring.kept.partition_point(|&i| i < lo);
        let to = ring.kept.partition_point(|&i| i <= hi);
        let Some(run) = ring.kept.get(from..to) else { return Ok(false) };
        if hi - lo <= LEAF || run.len() <= LEAF {
            let mut last = None;
            for &i in run {
                budget.spend(1)?;
                let Some(&c) = ring.at.get(i) else { continue };
                if self.covers(c, budget)? || last.is_some_and(|j| self.crosses(ring, own, j, i)) {
                    return Ok(true);
                }
                last = Some(i);
            }
            return Ok(false);
        }
        // The one kept segment with an end on each side of the middle: the others lie in a half.
        let mid = lo.midpoint(hi);
        let past = run.partition_point(|&i| i <= mid);
        if let (Some(&i), Some(&j)) = (past.checked_sub(1).and_then(|k| run.get(k)), run.get(past))
            && i < mid
            && self.crosses(ring, own, i, j)
        {
            return Ok(true);
        }
        Ok(self.blocked(ring, own, 2 * node + 1, (lo, mid), budget)? || self.blocked(ring, own, 2 * node + 2, (mid, hi), budget)?)
    }
}

/// Whether the simplified segment of shape `t`'s ring `r` from vertex `a` to vertex `b` crosses a
/// segment of its rings or of those of the shapes `near` it as they are kept, or sweeps over one of
/// their kept vertices ([`Swept`]).
fn breaks(
    shapes: &[Option<Shape>],
    (t, near): (usize, &[usize]),
    r: usize,
    (a, b): (usize, usize),
    budget: &mut Budget,
) -> Result<bool, Halt> {
    let Some(ring) = shapes.get(t).and_then(|p| p.as_ref()?.rings.get(r)) else { return Ok(false) };
    let (Some(&p), Some(&q), Some(at)) = (ring.at.get(a), ring.at.get(b), ring.at.get(a..=b)) else { return Ok(false) };
    let swept = Swept { p, q, at, reach: bbox_of(at) };
    budget.spend(at.len())?;
    for &s in std::iter::once(&t).chain(near) {
        budget.spend(1)?;
        let Some(shape) = shapes.get(s).and_then(Option::as_ref).filter(|shape| touch(shape.bbox, swept.reach)) else { continue };
        for (n, other) in shape.rings.iter().enumerate() {
            let own = (s == t && n == r).then_some((a, b));
            if swept.blocked(other, own, 0, (0, other.at.len().saturating_sub(1)), budget)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The vertex between `a` and `b` farthest from the segment joining them.
fn farthest(at: &[Coord<f64>], a: usize, b: usize) -> Option<usize> {
    let (p, q) = (*at.get(a)?, *at.get(b)?);
    let (dx, dy) = (q.x - p.x, q.y - p.y);
    let len2 = dx * dx + dy * dy;
    let off = |c: Coord<f64>| {
        let t = if len2 > 0.0 { (((c.x - p.x) * dx + (c.y - p.y) * dy) / len2).clamp(0.0, 1.0) } else { 0.0 };
        (c.x - (p.x + t * dx)).hypot(c.y - (p.y + t * dy))
    };
    (a + 1..b).filter_map(|k| at.get(k).map(|c| (k, off(*c)))).max_by(|x, y| x.1.total_cmp(&y.1)).map(|(k, _)| k)
}

/// Puts back vertices of shape `t` until none of its simplified segments crosses a segment of its
/// rings or of those of the shapes `near` it as they are kept, or sweeps over one of their kept
/// vertices. A vertex on a shared border is put back in the other rings that have it too
/// ([`put_back`]), at once, so a border is never looked at with its two sides apart. Counts them in
/// `added`, and gives the shapes that got some.
pub(crate) fn keep_apart(
    shapes: &mut [Option<Shape>],
    places: &Places,
    (t, near): (usize, &[usize]),
    added: &mut [usize],
    budget: &mut Budget,
) -> Result<Vec<usize>, Halt> {
    let mut more = Vec::new();
    loop {
        let mut changed = false;
        for r in 0..shapes.get(t).and_then(Option::as_ref).map_or(0, |p| p.rings.len()) {
            let kept = shapes.get(t).and_then(|p| p.as_ref()?.rings.get(r)).map(|ring| ring.kept.clone()).unwrap_or_default();
            for w in kept.windows(2) {
                let (a, b) = (w[0], w[1]);
                if b <= a + 1 || !breaks(shapes, (t, near), r, (a, b), budget)? {
                    continue;
                }
                let Some(k) = shapes.get(t).and_then(|p| farthest(&p.as_ref()?.rings.get(r)?.at, a, b)) else { continue };
                more.extend(put_back(shapes, places, (t, r, k), added)?);
                changed = true;
            }
        }
        if !changed {
            more.sort_unstable();
            more.dedup();
            return Ok(more);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use geo::{LineString, Polygon};

    fn c(x: f64, y: f64) -> Coord<f64> {
        Coord { x, y }
    }

    fn polygon(rings: &[&[(f64, f64)]]) -> MultiPolygon<f64> {
        let ring = |r: &[(f64, f64)]| LineString::new(r.iter().map(|&(x, y)| c(x, y)).collect());
        MultiPolygon::new(vec![Polygon::new(ring(rings[0]), rings[1..].iter().map(|r| ring(r)).collect())])
    }

    fn kept(s: &Shape) -> Vec<Vec<bool>> {
        s.masks().map(<[bool]>::to_vec).collect()
    }

    /// [`super::keep_apart`] of `target` beside `others`, no border shared: the number put back.
    fn keep_apart(target: &mut Shape, others: &[&Shape], budget: &mut Budget) -> Result<usize, Halt> {
        let mut shapes: Vec<Option<Shape>> = std::iter::once(&*target).chain(others.iter().copied()).cloned().map(Some).collect();
        let (near, mut added) = ((1..shapes.len()).collect::<Vec<_>>(), vec![0; shapes.len()]);
        super::keep_apart(&mut shapes, &Places::default(), (0, &near), &mut added, budget)?;
        *target = shapes.swap_remove(0).unwrap();
        Ok(added[0])
    }

    /// Simplifies a run by taking away what is within `tol` of the segment between its ends, or all
    /// of it stays.
    fn flatten(tol: f64) -> impl Fn(&[Coord<f64>]) -> Result<Run, Halt> {
        move |run| {
            let (p, q) = (run[0], run[run.len() - 1]);
            let long = apart(p, q).max(f64::MIN_POSITIVE);
            let flat = run.iter().all(|c| ((q.x - p.x) * (c.y - p.y) - (q.y - p.y) * (c.x - p.x)).abs() / long <= tol);
            Ok((if flat { vec![0, run.len() - 1] } else { (0..run.len()).collect() }, false))
        }
    }

    /// Segments meet where they cross or one's end lies on the other, not where they only share an
    /// end, nor where the simplified segment's own end lies on the other.
    #[test]
    fn segments_meet_where_they_cross_or_touch() {
        assert!(meets(c(0.0, 0.0), c(2.0, 2.0), c(0.0, 2.0), c(2.0, 0.0)));
        assert!(meets(c(0.0, 0.0), c(2.0, 0.0), c(1.0, 0.0), c(1.0, 1.0)));
        assert!(meets(c(0.0, 0.0), c(2.0, 0.0), c(-1.0, 0.0), c(1.0, 0.0)));
        assert!(!meets(c(0.0, 0.0), c(2.0, 0.0), c(2.0, 0.0), c(3.0, 1.0)));
        assert!(!meets(c(0.0, 0.0), c(2.0, 0.0), c(0.0, 1.0), c(2.0, 1.0)));
        assert!(!meets(c(1.0, 0.0), c(1.0, 2.0), c(0.0, 0.0), c(2.0, 0.0)));
        assert!(inside_or_on(&[c(0.0, 0.0), c(2.0, 0.0), c(2.0, 2.0)], c(1.5, 0.5)));
        assert!(inside_or_on(&[c(0.0, 0.0), c(2.0, 0.0), c(2.0, 2.0)], c(1.0, 0.0)));
        assert!(!inside_or_on(&[c(0.0, 0.0), c(2.0, 0.0), c(2.0, 2.0)], c(0.5, 1.5)));
    }

    /// #4522's notch: a square whose notch vertex Douglas–Peucker took away, and a triangle in the
    /// notch. The square's simplified top sweeps over the triangle: the notch vertex is put back,
    /// and nothing else is; alone it isn't, and out of work it says so.
    #[test]
    fn a_segment_sweeping_over_a_neighbour_gets_its_vertex_back() {
        let square = polygon(&[&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (5.0, 6.0), (0.0, 10.0), (0.0, 0.0)]]);
        let flat = polygon(&[&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0), (0.0, 0.0)]]);
        let triangle = polygon(&[&[(4.0, 7.5), (6.0, 7.5), (5.0, 9.5), (4.0, 7.5)]]);
        let simplified = || Shape::new(&square, &flat).unwrap().unwrap();
        let b = Shape::whole(&triangle).unwrap();
        let mut a = simplified();
        assert_eq!(keep_apart(&mut a, &[&b], &mut Budget::new(1_000)), Ok(1));
        assert_eq!(kept(&a), [vec![true; 6]]);
        let mut alone = simplified();
        assert_eq!(keep_apart(&mut alone, &[], &mut Budget::new(1_000)), Ok(0));
        assert_eq!(kept(&alone), [vec![true, true, true, false, true, true]]);
        assert_eq!(keep_apart(&mut simplified(), &[&b], &mut Budget::new(3)), Err(Halt::Work));
        // Both as parts of one feature: the same.
        let both = MultiPolygon::new(vec![square.0[0].clone(), triangle.0[0].clone()]);
        let mut one = Shape::new(&both, &MultiPolygon::new(vec![flat.0[0].clone(), triangle.0[0].clone()])).unwrap().unwrap();
        assert_eq!(keep_apart(&mut one, &[], &mut Budget::new(1_000)), Ok(1));
        assert_eq!(kept(&one), [vec![true; 6], vec![true; 4]]);
    }

    /// A peak whose top vertex Douglas–Peucker took away, with a hole in the peak: the simplified
    /// edge would sweep over the hole, so the top vertex is put back.
    #[test]
    fn a_segment_sweeping_over_a_hole_gets_its_vertex_back() {
        let peak = polygon(&[
            &[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (5.0, 14.0), (0.0, 10.0), (0.0, 0.0)],
            &[(4.0, 10.5), (5.0, 12.5), (6.0, 10.5), (4.0, 10.5)],
        ]);
        let flat = polygon(&[
            &[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0), (0.0, 0.0)],
            &[(4.0, 10.5), (5.0, 12.5), (6.0, 10.5), (4.0, 10.5)],
        ]);
        let mut a = Shape::new(&peak, &flat).unwrap().unwrap();
        assert_eq!(keep_apart(&mut a, &[], &mut Budget::new(1_000)), Ok(1));
        assert_eq!(kept(&a), [vec![true; 6], vec![true; 4]]);
        assert_eq!(a.kept_plane(), peak);
    }

    /// A square whose bottom runs along a neighbour's edge, its corners on that edge where the
    /// neighbour has no vertex (a T junction): its simplified bottom is no crossing.
    /// A closing vertex after one a hair from it is matched to itself, not to that one (CodeRabbit
    /// on #4987): the ring stays closed.
    #[test]
    fn the_exact_vertex_is_matched_where_one_a_hair_away_comes_first() {
        let ring = |c: &[(f64, f64)]| MultiPolygon::new(vec![Polygon::new(LineString::from(c.to_vec()), vec![])]);
        let before = ring(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0), (0.0, 1e-7), (0.0, 0.0)]);
        let after = ring(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0), (0.0, 0.0)]);
        let shape = Shape::new(&before, &after).unwrap().unwrap();
        assert_eq!(shape.masks().next().unwrap(), &[true, true, true, true, false, true]);
    }

    /// Of two vertices at one place the one kept is told by its place in the ring, a ring stored open
    /// is closed again, and places that aren't the rings' own are refused.
    #[test]
    fn a_vertex_kept_is_told_from_another_at_its_place() {
        let corners = [(0.0, 0.0), (2.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 0.0)];
        let before = polygon(&[&corners, &corners]);
        // The second is stored open, of 4 vertices.
        let shape = |at: &[usize]| Shape::kept(&before, [5, 4].into_iter(), at).unwrap();
        let masks = [vec![true, false, true, true, true], vec![true, false, true, true, true]];
        assert_eq!(kept(&shape(&[0, 2, 3, 4, 5, 7, 8, 5]).unwrap()), masks);
        assert!(shape(&[0, 2, 3, 4, 5, 7, 8, 9]).is_none());
        assert!(shape(&[5, 0]).is_none());
    }

    /// Segments whose plain determinants round to 0 at large coordinates still cross (CodeRabbit on
    /// #4987).
    #[test]
    fn segments_crossing_at_large_coordinates_meet() {
        let c = |x: f64, y: f64| Coord { x, y };
        assert!(meets(
            c(0.0, 0.0),
            c(1_000_000_000.0, 999_999_999.0),
            c(-999_999_999.0, -999_999_998.0),
            c(1_999_999_999.0, 1_999_999_997.0)
        ));
    }

    #[test]
    fn a_kept_vertex_on_a_neighbours_edge_is_no_crossing() {
        let square = polygon(&[&[(0.0, 0.0), (2.5, 0.2), (5.0, 0.0), (5.0, 5.0), (0.0, 5.0), (0.0, 0.0)]]);
        let flat = polygon(&[&[(0.0, 0.0), (5.0, 0.0), (5.0, 5.0), (0.0, 5.0), (0.0, 0.0)]]);
        let below = polygon(&[&[(-5.0, 0.0), (10.0, 0.0), (10.0, -5.0), (-5.0, -5.0), (-5.0, 0.0)]]);
        let mut a = Shape::new(&square, &flat).unwrap().unwrap();
        assert_eq!(keep_apart(&mut a, &[&Shape::whole(&below).unwrap()], &mut Budget::new(1_000)), Ok(0));
    }

    /// #5087: a ring of 4096 kept vertices, every other one taken away, takes under 2^20 units of
    /// work: an edge is not checked against all of them (2^24 units).
    #[test]
    fn a_long_ring_is_checked_without_walking_all_of_it_for_each_edge() {
        let circle = |step: usize| {
            let mut ring: Vec<Coord<f64>> = (0..8192)
                .step_by(step)
                .map(|i| {
                    let a = f64::from(i) / 8192.0 * std::f64::consts::TAU;
                    c(1e6 * a.cos(), 1e6 * a.sin())
                })
                .collect();
            ring.push(ring[0]);
            MultiPolygon::new(vec![Polygon::new(LineString::new(ring), Vec::new())])
        };
        let mut shape = Shape::new(&circle(1), &circle(2)).unwrap().unwrap();
        assert_eq!(keep_apart(&mut shape, &[], &mut Budget::new(1 << 20)), Ok(0));
    }

    /// #5087: a neighbour's one long edge through the notch, none of its kept vertices near, is
    /// found: its ends lie far apart among the neighbour's vertices, in different halves of its
    /// index.
    #[test]
    fn a_long_edge_across_the_index_is_found() {
        let square = polygon(&[&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (5.0, 6.0), (0.0, 10.0), (0.0, 0.0)]]);
        let flat = polygon(&[&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0), (0.0, 0.0)]]);
        // A rectangle whose left side alone passes the notch, from halfway along its top: that side
        // is vertices 32 to 96 of 256, the others are all kept.
        let corners = [c(52.0, 20.0), c(4.9, 20.0), c(4.9, -5.0), c(100.0, -5.0), c(100.0, 20.0), c(52.0, 20.0)];
        let mut before = vec![corners[0]];
        for (side, n) in corners.windows(2).zip([32, 64, 64, 64, 32]) {
            for i in 1..=n {
                let t = f64::from(i) / f64::from(n);
                before.push(c(side[0].x + t * (side[1].x - side[0].x), side[0].y + t * (side[1].y - side[0].y)));
            }
        }
        let after: Vec<Coord<f64>> = before.iter().enumerate().filter(|(i, _)| !(33..96).contains(i)).map(|(_, v)| *v).collect();
        let ring = |r: Vec<Coord<f64>>| MultiPolygon::new(vec![Polygon::new(LineString::new(r), Vec::new())]);
        let neighbour = Shape::new(&ring(before), &ring(after)).unwrap().unwrap();
        let mut target = Shape::new(&square, &flat).unwrap().unwrap();
        assert_eq!(keep_apart(&mut target, &[&neighbour], &mut Budget::new(10_000)), Ok(1));
    }

    /// A border two rings share, run along it either way, is simplified once and the same in both;
    /// with the neighbour kept whole it stays. `after` that isn't `before` with vertices taken away
    /// is `None`.
    #[test]
    fn a_shared_border_is_one_arc_and_shapes_match_their_vertices() {
        let left = polygon(&[&[(0.0, 0.0), (5.0, 0.0), (5.2, 5.0), (5.0, 10.0), (0.0, 10.0), (0.0, 0.0)]]);
        let left_flat = polygon(&[&[(0.0, 0.0), (5.0, 0.0), (5.0, 10.0), (0.0, 10.0), (0.0, 0.0)]]);
        let right = polygon(&[&[(5.0, 0.0), (10.0, 0.0), (10.0, 10.0), (5.0, 10.0), (5.2, 5.0), (5.0, 0.0)]]);
        let run = |whole: [bool; 3], tol: f64| {
            let mut shapes = vec![Shape::new(&left, &left_flat).unwrap(), Some(Shape::whole(&right).unwrap()), None];
            let mut budget = Budget::new(1_000);
            let mut places = Places::new(&shapes, &whole, &mut budget).unwrap();
            let arcs = simplify_arcs(&mut shapes, &mut places, &whole, &mut budget, flatten(tol)).unwrap();
            (arcs, kept(shapes[0].as_ref().unwrap()), kept(shapes[1].as_ref().unwrap()))
        };
        let once = Arcs { shared: 1, cut: vec![Some(false), Some(false), None] };
        assert_eq!(
            run([false; 3], 1.0),
            (once.clone(), vec![vec![true, true, false, true, true, true]], vec![vec![true, true, true, true, false, true]])
        );
        // Nothing to take away: none is said to be simplified.
        assert_eq!(run([false; 3], 0.1), (Arcs { shared: 0, ..once }, vec![vec![true; 6]], vec![vec![true; 6]]));
        let (arcs, a, b) = run([false, true, false], 1.0);
        assert_eq!((arcs.shared, a, b), (0, vec![vec![true; 6]], vec![vec![true; 6]]));
        // Out of work on the border, both are said to keep more.
        let mut shapes = [&left, &right].map(|p| Some(Shape::whole(p).unwrap()));
        let mut budget = Budget::new(1_000);
        let mut places = Places::new(&shapes, &[false; 2], &mut budget).unwrap();
        let out = |run: &[Coord<f64>]| Ok(((0..run.len()).collect(), run.iter().any(|c| c.x == 5.2)));
        assert_eq!(simplify_arcs(&mut shapes, &mut places, &[false; 2], &mut budget, out).unwrap().cut, [Some(true); 2]);
        let moved = polygon(&[&[(0.0, 0.0), (5.0, 0.0), (6.0, 6.0), (0.0, 10.0), (0.0, 0.0)]]);
        assert!(Shape::new(&left, &moved).unwrap().is_none());
        assert!(Shape::new(&left, &MultiPolygon::new(vec![left.0[0].clone(), left.0[0].clone()])).unwrap().is_none());
    }

    /// A ring whose two borders would both become the segment between their ends gets a corner back,
    /// and the neighbour on that border the same one.
    #[test]
    fn a_ring_between_two_borders_keeps_three_corners() {
        let lens = polygon(&[&[(0.0, 0.0), (5.0, 1.0), (10.0, 0.0), (5.0, -2.0), (0.0, 0.0)]]);
        let above = polygon(&[&[(0.0, 9.0), (10.0, 9.0), (10.0, 0.0), (5.0, 1.0), (0.0, 0.0), (0.0, 9.0)]]);
        let below = polygon(&[&[(0.0, -9.0), (0.0, 0.0), (5.0, -2.0), (10.0, 0.0), (10.0, -9.0), (0.0, -9.0)]]);
        let mut shapes: Vec<Option<Shape>> = [&lens, &above, &below].map(|p| Some(Shape::whole(p).unwrap())).into();
        let (whole, mut added, mut budget) = ([false; 3], [0; 3], Budget::new(1_000));
        let mut places = Places::new(&shapes, &whole, &mut budget).unwrap();
        let arcs = simplify_arcs(&mut shapes, &mut places, &whole, &mut budget, flatten(3.0)).unwrap();
        assert_eq!(arcs.shared, 2);
        assert_eq!(kept(shapes[0].as_ref().unwrap()), [vec![true, false, true, false, true]]);
        keep_corners(&mut shapes, &places, &arcs, &mut added, &mut budget).unwrap();
        assert_eq!(kept(shapes[0].as_ref().unwrap()), [vec![true, false, true, true, true]]);
        assert_eq!(added, [1, 0, 1]);
        assert_eq!(kept(shapes[1].as_ref().unwrap()), [vec![true, true, true, false, true, true]]);
        assert_eq!(kept(shapes[2].as_ref().unwrap()), [vec![true; 6]]);
    }
}

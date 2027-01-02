//! A `.dxf` export reads back with our DXF reader: the same shapes within a millimetre, on the layers
//! a field names, and what a drawing can't hold is said or refused (#6396).

use rustgis_data::capped::Limit;
use rustgis_data::dxf::{Options, read};
use rustgis_data::io::{DxfLook, dxf_within, write_bytes, write_dxf, write_path};
use rustgis_data::loss::{LossCode, Note};
use rustgis_data::raster::Crs;
use rustgis_data::{Coord, Dataset, Field, FieldType, Geometry, GeometryType, Shape, Value, Zm};

const UTM: u32 = 32632;

fn layer(name: &str, kind: GeometryType, fields: &[(&str, FieldType)]) -> Dataset {
    let mut ds = Dataset::new(name, kind, fields.iter().map(|(name, ty)| Field::new(*name, *ty)).collect());
    ds.crs = Crs::from_epsg(UTM);
    ds.held_in = Crs::from_epsg(UTM).unwrap();
    ds
}

fn at(places: &[[f64; 2]]) -> Vec<Coord> {
    places.iter().map(|[x, y]| Coord::new(500_000.0 + x, 5_200_000.0 + y)).collect()
}

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

/// The drawing of `ds` in its own system, and what it says.
fn drawn(ds: &Dataset, look: &DxfLook) -> (Vec<u8>, usize, Vec<Note>) {
    let (bytes, left_out, notes, _) = dxf_within(ds, "out.dxf", ds.coord_crs(), look, &Limit::none()).unwrap();
    (bytes, left_out, notes)
}

fn layers_of(bytes: &[u8]) -> Vec<Dataset> {
    read("out.dxf", bytes, &Options::default()).unwrap().into_iter().map(|(ds, _)| ds).collect()
}

fn column(ds: &Dataset, name: &str) -> Vec<Value> {
    let field = ds.field_index(name).unwrap();
    (0..ds.features.len()).map(|row| ds.value(row, field).to_value()).collect()
}

fn codes(notes: &[Note]) -> Vec<LossCode> {
    notes.iter().filter_map(|n| n.loss).collect()
}

fn lines_of(ds: &Dataset) -> Vec<Vec<Coord>> {
    let mut all = Vec::new();
    for row in ds.features.rows() {
        match row.geometry().as_deref() {
            Some(Geometry::Line(parts)) => all.extend(parts.iter().cloned()),
            other => panic!("{other:?}"),
        }
    }
    all
}

fn same(a: &[Coord], b: &[Coord]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| (a.x - b.x).abs() < 1e-3 && (a.y - b.y).abs() < 1e-3)
}

#[test]
fn each_kind_reads_back_in_place_on_the_layers_a_field_names() {
    let look = DxfLook { layer_field: Some(0), ..Default::default() };
    let mut wells = layer("Wells", GeometryType::Point, &[("zone", FieldType::Text)]);
    let places = at(&[[0.123_4, 0.0], [10.0, 20.0], [5.0, 7.5]]);
    for (place, zone) in places.iter().zip(["Água", "東京", "Água"]) {
        wells.push(Some(Geometry::Point(*place)), vec![text(zone)]);
    }
    let (bytes, left_out, notes) = drawn(&wells, &look);
    assert_eq!((left_out, codes(&notes)), (0, vec![]), "{notes:?}");
    let back = layers_of(&bytes);
    assert_eq!(back.len(), 1);
    let found: Vec<Coord> = back[0].features.rows().map(|r| r.geometry().unwrap().label_point().unwrap()).collect();
    assert!(same(&found, &places), "{found:?}");
    assert_eq!(column(&back[0], "layer"), [text("Água"), text("東京"), text("Água")]);

    let mut roads = layer("Roads", GeometryType::Polyline, &[("class", FieldType::Integer)]);
    let parts = [at(&[[0.0, 0.0], [1.5, 2.25], [3.0, 0.0]]), at(&[[9.0, 9.0], [8.0, 8.0]])];
    roads.push(Some(Geometry::Line(vec![parts[0].clone()])), vec![Value::Int(1)]);
    roads.push(Some(Geometry::Line(vec![parts[1].clone()])), vec![Value::Int(2)]);
    let back = layers_of(&drawn(&roads, &look).0);
    assert!(lines_of(&back[0]).iter().zip(&parts).all(|(a, b)| same(a, b)));
    assert_eq!(column(&back[0], "layer"), [text("1"), text("2")]);
    assert_eq!(column(&back[0], "entity"), [text("LWPOLYLINE"), text("LWPOLYLINE")]);
}

#[test]
fn a_polygon_with_a_hole_is_two_closed_polylines_on_one_layer() {
    let mut lots = layer("Lots", GeometryType::Polygon, &[("use", FieldType::Text), ("area", FieldType::Double)]);
    let outer = at(&[[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0], [0.0, 0.0]]);
    let hole = at(&[[2.0, 2.0], [2.0, 4.0], [4.0, 4.0], [2.0, 2.0]]);
    lots.push(Some(Geometry::Polygon(vec![vec![outer.clone(), hole.clone()]])), vec![text("Park"), Value::Float(1.0)]);
    let (bytes, _, notes) = drawn(&lots, &DxfLook { layer_field: Some(0), ..Default::default() });
    let back = layers_of(&bytes);
    let rings = lines_of(&back[0]);
    assert!(rings.len() == 2 && same(&rings[0], &outer) && same(&rings[1], &hole), "{rings:?}");
    assert_eq!(column(&back[0], "layer"), [text("Park"), text("Park")]);
    // Closed by its flag, without the first vertex again.
    let file = String::from_utf8(bytes).unwrap();
    assert_eq!(file.matches("AcDbPolyline\r\n90\r\n4\r\n70\r\n1\r\n").count(), 1);
    assert_eq!(file.matches("AcDbPolyline\r\n90\r\n3\r\n70\r\n1\r\n").count(), 1);
    // The outlines and the field not written are said.
    assert_eq!(codes(&notes), [LossCode::DroppedColumn, LossCode::ChangedCadEntities], "{notes:?}");
    assert!(notes[0].as_str().ends_with("no attribute table: area"), "{}", notes[0].as_str());
}

#[test]
fn heights_are_kept_and_a_missing_one_stays_missing() {
    let mut pipes = layer("Pipes", GeometryType::Polyline, &[]);
    let line = at(&[[0.0, 0.0], [5.0, 0.0], [9.0, 1.0]]);
    let zm = Zm::new(Some(vec![12.5, f64::NAN, -3.0]), None).unwrap();
    pipes.push_shape(Some(Shape::with_zm(Geometry::Line(vec![line.clone()]), zm).unwrap()), Vec::new());
    let back = layers_of(&drawn(&pipes, &DxfLook::default()).0);
    assert!(same(&lines_of(&back[0])[0], &line));
    assert_eq!(column(&back[0], "entity"), [text("POLYLINE")]);
    let row = back[0].features.row(0).unwrap();
    let z: Vec<f64> = row.zm().unwrap().z().unwrap().to_vec();
    assert!(z[0] == 12.5 && z[1].is_nan() && z[2] == -3.0, "{z:?}");
    let mut wells = layer("Wells", GeometryType::Point, &[]);
    let zm = Zm::new(Some(vec![7.25]), None).unwrap();
    wells.push_shape(Some(Shape::with_zm(Geometry::Point(line[0]), zm).unwrap()), Vec::new());
    let (bytes, _, notes) = drawn(&wells, &DxfLook::default());
    assert_eq!(column(&layers_of(&bytes)[0], "elevation"), [Value::Float(7.25)]);
    assert!(notes.is_empty(), "{notes:?}");
    // A point always has a height there, and a line with none is a flat one: both are at 0, which is
    // said where others of the layer have a height. A layer without any has none to miss.
    wells.push(Some(Geometry::Point(line[1])), Vec::new());
    let zm = Zm::new(Some(vec![4.0, f64::NAN]), None).unwrap();
    wells.push_shape(Some(Shape::with_zm(Geometry::MultiPoint(line[1..].to_vec()), zm).unwrap()), Vec::new());
    pipes.push(Some(Geometry::Line(vec![line.clone()])), Vec::new());
    for (ds, at_zero) in [(&wells, "2 feature(s)"), (&pipes, "1 feature(s)")] {
        let (_, _, notes) = drawn(ds, &DxfLook::default());
        let said: Vec<&Note> = notes.iter().filter(|n| n.as_str().contains("at height 0")).collect();
        assert!(said.len() == 1 && said[0].as_str().contains(at_zero), "{notes:?}");
        assert_eq!(said[0].loss, Some(LossCode::ChangedCadEntities));
    }
    let mut flat = layer("Flat", GeometryType::Point, &[]);
    flat.push(Some(Geometry::Point(line[0])), Vec::new());
    assert!(drawn(&flat, &DxfLook::default()).2.is_empty());
}

#[test]
fn names_a_drawing_cant_have_are_replaced_and_said() {
    let mut ds = layer("Plan: 1/500", GeometryType::Point, &[("zone", FieldType::Text)]);
    let values = [text("A/B"), text("a_b"), Value::Null, text("C")];
    for value in &values {
        ds.push(Some(Geometry::Point(at(&[[0.0, 0.0]])[0])), vec![value.clone()]);
    }
    let (bytes, _, notes) = drawn(&ds, &DxfLook { layer_field: Some(0), ..Default::default() });
    // `a_b` is the layer `A_B`, and the one without a value is on the map layer's.
    assert_eq!(column(&layers_of(&bytes)[0], "layer"), [text("A_B"), text("A_B"), text("Plan_ 1_500"), text("C")]);
    assert_eq!(codes(&notes), [LossCode::ChangedCadLayer, LossCode::ChangedCadLayer], "{notes:?}");
    assert!(notes[0].as_str().contains("1 value(s) of zone") && notes[0].as_str().contains("'A/B' as 'A_B'"), "{}", notes[0].as_str());
    assert!(notes[2].as_str().contains("1 feature(s) have no value in zone"), "{notes:?}");
    // Without a field, they are all on the layer named after the map's.
    let (bytes, _, notes) = drawn(&ds, &DxfLook::default());
    assert!(column(&layers_of(&bytes)[0], "layer").iter().all(|l| *l == text("Plan_ 1_500")));
    assert_eq!(codes(&notes), [LossCode::DroppedColumn, LossCode::ChangedCadLayer]);
    // A name that would end its line and start another group is one name.
    let mut ds = layer("x\r\n0\r\nEOF", GeometryType::Point, &[]);
    ds.push(Some(Geometry::Point(at(&[[0.0, 0.0]])[0])), Vec::new());
    assert_eq!(column(&layers_of(&drawn(&ds, &DxfLook::default()).0)[0], "layer"), [text("x__0__EOF")]);
}

#[test]
fn a_field_is_written_as_text_at_the_label_points() {
    let mut ds = layer("Lots", GeometryType::Polygon, &[("name", FieldType::Text)]);
    let square = |x: f64| Geometry::Polygon(vec![vec![at(&[[x, 0.0], [x + 10.0, 0.0], [x + 10.0, 10.0], [x, 10.0], [x, 0.0]])]]);
    for (x, name) in [(0.0, text("50%% x^2 São")), (20.0, text("two\nlines")), (40.0, text(" "))] {
        ds.push(Some(square(x)), vec![name]);
    }
    let (bytes, _, notes) = drawn(&ds, &DxfLook { text_field: Some(0), ..Default::default() });
    let back = layers_of(&bytes);
    let texts = back.iter().find(|ds| ds.geometry_type == GeometryType::Point).unwrap();
    assert_eq!(column(texts, "text"), [text("50%% x^2 São"), text("two lines")]);
    let place = texts.features.row(0).unwrap().geometry().unwrap().label_point().unwrap();
    assert!(same(&[place], &at(&[[5.0, 5.0]])), "{place:?}");
    assert_eq!(codes(&notes), [LossCode::ChangedCadEntities, LossCode::ChangedCut], "{notes:?}");
}

#[test]
fn colours_are_the_layers_or_the_features_own() {
    let mut ds = layer("Wells", GeometryType::Point, &[]);
    for _ in 0..3 {
        ds.push(Some(Geometry::Point(at(&[[0.0, 0.0]])[0])), Vec::new());
    }
    let colour = |row: usize| (row != 2).then_some(if row == 0 { [255, 0, 0] } else { [0, 0, 250] });
    let (bytes, ..) = drawn(&ds, &DxfLook { colour: Some(&colour), ..Default::default() });
    // The layer is red, the second point blue, and the third, which draws nothing, as its layer.
    assert_eq!(column(&layers_of(&bytes)[0], "color"), [Value::Int(1), Value::Int(5), Value::Int(1)]);
    let file = String::from_utf8(bytes).unwrap();
    assert_eq!((file.matches("\r\n420\r\n16711680\r\n").count(), file.matches("\r\n420\r\n250\r\n").count()), (1, 1));
}

/// Every handle is given once, the next one is past them, and each owner is there: what a CAD program
/// checks as it opens a drawing.
#[test]
fn handles_are_unique_and_owners_exist() {
    let mut ds = layer("Mix", GeometryType::Polyline, &[("name", FieldType::Text)]);
    let line = at(&[[0.0, 0.0], [5.0, 0.0], [9.0, 1.0]]);
    let zm = Zm::new(Some(vec![1.0, 2.0, 3.0]), None).unwrap();
    ds.push_shape(Some(Shape::with_zm(Geometry::Line(vec![line.clone()]), zm).unwrap()), vec![text("a")]);
    ds.push(Some(Geometry::Line(vec![line.clone(), line])), vec![text("b")]);
    let look = DxfLook { layer_field: Some(0), text_field: Some(0), ..Default::default() };
    let file = String::from_utf8(drawn(&ds, &look).0).unwrap();
    let lines: Vec<&str> = file.lines().collect();
    let pairs: Vec<(&str, &str)> = lines.chunks(2).map(|p| (p[0], p[1])).collect();
    let hex = |v: &str| u64::from_str_radix(v, 16).unwrap();
    let seed = pairs.iter().position(|p| *p == ("9", "$HANDSEED")).unwrap() + 1;
    let mut handles: Vec<u64> =
        pairs.iter().enumerate().filter(|(i, (c, _))| *i != seed && matches!(*c, "5" | "105")).map(|(_, (_, v))| hex(v)).collect();
    let count = handles.len();
    handles.sort_unstable();
    handles.dedup();
    assert_eq!(handles.len(), count, "a handle is given twice");
    assert!(hex(pairs[seed].1) > *handles.last().unwrap());
    for (code, owner) in pairs.iter().filter(|(c, _)| matches!(*c, "330" | "350")) {
        assert!(*owner == "0" || handles.contains(&hex(owner)), "{code} {owner}");
    }
    // Each section and table that starts ends.
    let named = |v: &str| pairs.iter().filter(|p| **p == ("0", v)).count();
    assert_eq!((named("SECTION"), named("TABLE"), named("EOF")), (named("ENDSEC"), named("ENDTAB"), 1));
}

#[test]
fn a_layer_that_isnt_projected_is_refused_with_its_zone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.dxf");
    let mut ds = Dataset::new("Places", GeometryType::Point, Vec::new());
    ds.push(Some(Geometry::Point(Coord::new(-42.9, -20.8))), Vec::new());
    for error in [write_path(&ds, &path).unwrap_err(), write_dxf(&ds, &path, Crs::LonLat, &DxfLook::default()).map(|_| ()).unwrap_err()] {
        let error = error.to_string();
        assert!(error.contains("isn't projected") && error.contains("EPSG:32723 (WGS 84 / UTM zone 23S)"), "{error}");
    }
    assert!(write_bytes(&ds, "dxf").is_err());
    let table = Dataset::new("Table", GeometryType::None, Vec::new());
    assert!(
        write_dxf(&table, &path, Crs::from_epsg(UTM).unwrap(), &DxfLook::default()).is_err_and(|e| e.to_string().contains("no geometry"))
    );
    assert!(!path.exists());
    // In a projected system, each place is converted as it is written.
    let (written, _) = write_dxf(&ds, &path, Crs::from_epsg(32723).unwrap(), &DxfLook::default()).unwrap();
    assert_eq!(written.left_out, 0);
    let back = read("out.dxf", &std::fs::read(&path).unwrap(), &Options { crs: Crs::from_epsg(32723), ..Default::default() }).unwrap();
    let place = back[0].0.features.row(0).unwrap().geometry().unwrap().label_point().unwrap();
    let place = back[0].0.coord_crs().transformer().unwrap().to_lonlat(place).unwrap();
    // A hundred-millionth of a degree is about a millimetre.
    assert!((place.x + 42.9).abs() < 1e-8 && (place.y + 20.8).abs() < 1e-8, "{place:?}");
}

#[test]
fn what_cant_be_drawn_is_left_out_and_said() {
    let mut ds = layer("Roads", GeometryType::Polyline, &[("id", FieldType::Integer)]);
    let mut broken = at(&[[0.0, 0.0], [1.0, 1.0], [2.0, 0.0]]);
    broken[1].x = f64::NAN;
    ds.push(Some(Geometry::Line(vec![broken, at(&[[5.0, 5.0]])])), vec![Value::Int(1)]);
    ds.push(None, vec![Value::Int(2)]);
    ds.push(Some(Geometry::Line(vec![at(&[[5.0, 5.0]])])), vec![Value::Int(3)]);
    let (bytes, left_out, notes) = drawn(&ds, &DxfLook::default());
    assert_eq!(left_out, 2);
    assert!(same(&lines_of(&layers_of(&bytes)[0])[0], &at(&[[0.0, 0.0], [2.0, 0.0]])));
    assert_eq!(codes(&notes), [LossCode::DroppedColumn, LossCode::DroppedGeometry], "{notes:?}");
    assert!(notes[1].as_str().contains("1 vertices") && notes[1].as_str().contains("2 line(s)"), "{}", notes[1].as_str());
    // Too many values to be layers, and a file past the room for it, are refused.
    let mut ids = layer("Ids", GeometryType::Point, &[("id", FieldType::Integer)]);
    for id in 0..10_001 {
        ids.push(Some(Geometry::Point(at(&[[0.0, 0.0]])[0])), vec![Value::Int(id)]);
    }
    let refused = |look: &DxfLook, limit: &Limit| dxf_within(&ids, "out.dxf", ids.coord_crs(), look, limit).unwrap_err().to_string();
    assert!(refused(&DxfLook { layer_field: Some(0), ..Default::default() }, &Limit::none()).contains("more than 10000 different values"));
    let limit = Limit::new(4096);
    refused(&DxfLook::default(), &limit);
    assert!(limit.passed(), "refused for its size");
}

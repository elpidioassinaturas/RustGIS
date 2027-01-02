//! `share.exportLayer` to a `.dxf`: the features a definition query keeps, in the colours the map
//! draws them in, on the layers `"layerField"` names and labelled by `"textField"` (#6396).

use rustgis_data::dxf::{Options, read};
use rustgis_data::loss::LossCode;
use rustgis_data::raster::Crs;
use rustgis_data::{Coord, Dataset, Field, FieldType, Geometry, GeometryType, Value as Cell};
use rustgis_engine::Session;
use serde_json::{Value, json};

use crate::common::{new_session, temp_dir::Dir};

/// A map with lots of three uses in UTM 32 N, places in longitude/latitude, and a table.
fn session() -> Session {
    let mut s = new_session(Default::default());
    let fields = ["use", "name", "owner"].map(|name| Field::new(name, FieldType::Text));
    let mut lots = Dataset::new("Lots", GeometryType::Polygon, fields.to_vec());
    lots.crs = Crs::from_epsg(32632);
    lots.held_in = Crs::from_epsg(32632).unwrap();
    for (i, usage) in ["Road", "Park", "House", "Park"].into_iter().enumerate() {
        let x = 500_000.0 + 20.0 * i as f64;
        let ring = [(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0), (0.0, 0.0)].map(|(dx, dy)| Coord::new(x + dx, 5_200_000.0 + dy));
        let values = [usage.to_string(), format!("lot {i}"), "x".into()].map(Cell::Text);
        lots.push(Some(Geometry::Polygon(vec![vec![ring.to_vec()]])), values.to_vec());
    }
    s.map_mut().add_dataset(lots);
    let mut places = Dataset::new("Places", GeometryType::Point, Vec::new());
    places.push(Some(Geometry::Point(Coord::new(9.5, 47.0))), Vec::new());
    s.map_mut().add_dataset(places);
    s.run("layer.symbology", &json!({"layer": "Lots", "type": "unique", "field": "use"})).unwrap();
    s
}

fn texts(ds: &Dataset, field: &str) -> Vec<String> {
    let field = ds.field_index(field).unwrap();
    (0..ds.features.len()).map(|row| ds.value(row, field).to_string()).collect()
}

/// The true colours of the layers and of the entities with one of their own, in the file's order.
fn true_colours(file: &str) -> Vec<u32> {
    let lines: Vec<&str> = file.lines().collect();
    lines.chunks(2).filter(|pair| pair[0] == "420").map(|pair| pair[1].parse().unwrap()).collect()
}

#[test]
fn a_drawing_has_the_layers_texts_and_colours_of_the_features_kept() {
    let dir = Dir::new("drawing");
    let path = dir.0.join("lots.dxf");
    let mut s = session();
    // The first row is left out, so the colours are of the rows written, not of the layer's.
    s.run("layer.definitionQuery", &json!({"layer": "Lots", "where": "use <> 'Road'"})).unwrap();
    let mark = s.notice_mark();
    let answer = s.run("share.exportLayer", &json!({"layer": "Lots", "path": path, "layerField": "USE", "textField": "name"})).unwrap();
    assert_eq!((answer["features"].clone(), answer["crs"].clone()), (json!(3), json!("EPSG:32632")), "{answer}");
    let bytes = std::fs::read(&path).unwrap();
    let back = read("lots.dxf", &bytes, &Options::default()).unwrap();
    let of = |kind: GeometryType| &back.iter().find(|(ds, _)| ds.geometry_type == kind).unwrap().0;
    assert_eq!(texts(of(GeometryType::Polyline), "layer"), ["Park", "House", "Park"]);
    assert_eq!(texts(of(GeometryType::Point), "text"), ["lot 1", "lot 2", "lot 3"]);
    let lots = s.map().layer_by_name("Lots").unwrap().clone();
    let colour = |row: usize| {
        let c = lots.symbol(row).shown_colour(GeometryType::Polygon).unwrap();
        u32::from(c.r()) << 16 | u32::from(c.g()) << 8 | u32::from(c.b())
    };
    // One colour for each layer, which its lots and their texts share.
    assert_ne!(colour(1), colour(2));
    assert_eq!(true_colours(&String::from_utf8(bytes).unwrap()), [colour(1), colour(2)]);
    let said: Vec<_> = s.notices_since(mark).iter().map(|n| (n.loss(), n.text.clone())).collect();
    let of_code = |code: LossCode| said.iter().filter(|(c, _)| *c == Some(code)).map(|(_, t)| t.as_str()).collect::<Vec<_>>();
    let [system] = of_code(LossCode::DroppedCrsName)[..] else { panic!("{said:?}") };
    assert!(system.contains("EPSG:32632"), "{system}");
    let [fields] = of_code(LossCode::DroppedColumn)[..] else { panic!("{said:?}") };
    assert!(fields.ends_with("table: owner"), "{fields}");
    // On one layer, a feature of another colour than the first has its own.
    let path = dir.0.join("one.dxf");
    s.run("share.exportLayer", &json!({"layer": "Lots", "path": path})).unwrap();
    assert_eq!(true_colours(&std::fs::read_to_string(&path).unwrap()), [colour(1), colour(2)]);
}

#[test]
fn a_drawing_is_refused_where_it_cant_be_made() {
    let dir = Dir::new("drawing-refused");
    let mut s = session();
    let mut refused = |command: &str, file: &str, more: Value, why: &str| {
        let path = dir.0.join(file);
        let mut p = json!({"path": path});
        p.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        let error = s.run(command, &p).unwrap_err();
        assert!(error.contains(why), "{error}");
        assert!(!path.exists());
    };
    refused("share.exportLayer", "a.dxf", json!({"layer": "Places"}), "EPSG:32632 (WGS 84 / UTM zone 32N)");
    refused("share.exportLayer", "a.dxf", json!({"layer": "Lots", "crs": "EPSG:4326"}), "isn't projected");
    refused("share.exportLayer", "a.dxf", json!({"layer": "Lots", "layerField": "usage"}), "layerField: Lots has no field 'usage'");
    refused("share.exportLayer", "a.dxf", json!({"layer": "Lots", "textField": 3}), "textField must be a field's name");
    refused("share.exportLayer", "a.csv", json!({"layer": "Lots", "textField": "name"}), "textField is for a drawing");
    let path = dir.0.join("places.dxf");
    s.run("share.exportLayer", &json!({"layer": "Places", "path": path, "crs": "EPSG:32632"})).unwrap();
    assert!(path.exists());
}

//! Rasters the tests of this crate, and of the crates over it, draw and read layouts from (#2863).
#![allow(clippy::expect_used, reason = "a test grid that fails to build is a broken test, said at once")]

use rustgis_data::raster::{ColorHint, Crs, GeoTransform, Raster};
use rustgis_geom::Coord;

/// A one-band grid in `crs` of `cols` × `rows` square cells of `cell`, its top-left corner at
/// `(x0, y0)`, each cell `z` of its centre's x and y.
pub fn grid(crs: Crs, (x0, y0): (f64, f64), cell: f64, (cols, rows): (usize, usize), z: impl Fn(f64, f64) -> f64) -> Raster {
    let data = (0..rows * cols).map(|i| z(x0 + ((i % cols) as f64 + 0.5) * cell, y0 - ((i / cols) as f64 + 0.5) * cell) as f32).collect();
    let gt = GeoTransform { origin_x: x0, origin_y: y0, pixel_width: cell, pixel_height: -cell };
    Raster::new("dem", cols as u32, rows as u32, vec![data], gt, crs, None, ColorHint::Gray, "Float32").expect("a grid")
}

/// The Mantiqueira's [`grid`] of #2863: 30 m in UTM 23S, 48 × 30 km round (-44.715, -22.412),
/// where a 186 × 112 mm frame at 1:200,000 shows the Agulhas Negras; `z` of easting and northing.
pub fn mantiqueira(z: impl Fn(f64, f64) -> f64) -> Raster {
    let crs = Crs::from_epsg(31983).expect("UTM 23S");
    let mid = crs.transformer().expect("UTM 23S").from_lonlat(Coord::new(-44.715, -22.412)).expect("the centre");
    let cell = 30.0;
    let (x0, y0) = (((mid.x - 24_000.0) / cell).round() * cell, ((mid.y + 15_000.0) / cell).round() * cell);
    grid(crs, (x0, y0), cell, (1600, 1000), z)
}

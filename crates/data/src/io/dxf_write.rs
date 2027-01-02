//! Writes a layer as an ASCII `.dxf` drawing of AutoCAD 2007's version, the first whose text is
//! UTF-8, from the published DXF reference: points as POINT, lines and polygon rings as LWPOLYLINE
//! (a ring closed), or as a 3D POLYLINE where their vertices have heights. Each feature is converted
//! and written as it is reached, so neither the drawing nor a converted copy of the layer is held.

use std::collections::HashMap;
use std::fmt::{Display, Write as _};
use std::io::Write;
use std::path::Path;
use std::sync::LazyLock;

use rustgis_geom::{Coord, Extent};

use super::{DeclarationChanges, ParquetLayout, PathWritten, Placing, export_conversion, lonlat_extent_placed, unplaced_export_note};
use crate::capped::Limit;
use crate::loss::{LossCode, Note};
use crate::raster::Crs;
use crate::{DataError, Dataset, Geometry, GeometryType, Result, ValueRef, ZmHeld};

/// The most layers a drawing is given: past it the field tells features apart rather than grouping
/// them, and no CAD program's list of layers is of use.
const MAX_LAYERS: usize = 10_000;
/// The most characters in a layer's name.
const MAX_NAME: usize = 255;
/// The most bytes of a TEXT as written: a string is at most 2,049 single-byte characters.
const MAX_TEXT: usize = 2_048;
/// The characters a layer's name isn't given: those it can't have, and `^`, which starts a code.
const NOT_IN_NAMES: &[char] = &['<', '>', '/', '\\', '"', ':', ';', '?', '*', '|', ',', '=', '`', '^'];

/// How a drawing shows a layer. By default, every feature is on one layer named after it, in the
/// colour a CAD program gives a new layer, and nothing is labelled.
#[derive(Clone, Copy, Default)]
pub struct DxfLook<'a> {
    /// The field whose values are the names of the drawing's layers.
    pub layer_field: Option<usize>,
    /// The field also written as TEXT at each feature's label point.
    pub text_field: Option<usize>,
    /// The colour of the feature in a row; `None` for one that draws nothing.
    pub colour: Option<&'a dyn Fn(usize) -> Option<[u8; 3]>>,
}

// The handles of what every drawing has; the features' own start past them.
const VPORTS: u64 = 0x1;
const LTYPES: u64 = 0x2;
const LAYERS: u64 = 0x3;
const STYLES: u64 = 0x4;
const VIEWS: u64 = 0x5;
const UCSS: u64 = 0x6;
const APPIDS: u64 = 0x7;
const DIMSTYLES: u64 = 0x8;
const BLOCK_RECORDS: u64 = 0x9;
const MODEL: u64 = 0x11;
const PAPER: u64 = 0x12;
const ROOT: u64 = 0x17;
const GROUPS: u64 = 0x18;
const LAYER_ZERO: u64 = 0x19;
const FIRST: u64 = 0x20;

/// A layer of the drawing: its name, and the colour of the first feature on it that has one, which
/// the others on it are written by when theirs is the same.
struct CadLayer {
    name: String,
    colour: Option<[u8; 3]>,
}

/// The layers of a drawing, and which one each value of the layer field goes on.
struct CadLayers {
    layers: Vec<CadLayer>,
    by_value: HashMap<String, usize>,
    /// The layer named after the map's, for the features without a value, when one needs it.
    own: Option<usize>,
    /// Values written as another name, the first few with it.
    renamed: usize,
    examples: Vec<String>,
    /// Values on the layer of another value, which their names don't tell apart.
    merged: usize,
    /// Features without a value.
    without: usize,
}

/// `text` as the name of a layer, and whether that is the text itself: none of [`NOT_IN_NAMES`] nor
/// a control character, at most [`MAX_NAME`] characters, and no space at either end.
fn layer_name(text: &str) -> (String, bool) {
    let name: String =
        text.trim().chars().take(MAX_NAME).map(|c| if c.is_control() || NOT_IN_NAMES.contains(&c) { '_' } else { c }).collect();
    let same = name == text;
    (name, same)
}

impl CadLayers {
    /// Those of `ds`, each coloured by `look`.
    fn of(ds: &Dataset, look: &DxfLook<'_>) -> Result<Self> {
        let mut out =
            CadLayers { layers: Vec::new(), by_value: HashMap::new(), own: None, renamed: 0, examples: Vec::new(), merged: 0, without: 0 };
        // Names there don't tell capital letters from small ones.
        let mut by_name = HashMap::new();
        let own = match layer_name(&ds.name) {
            (name, _) if name.is_empty() => "0".to_string(),
            (name, _) => name,
        };
        if look.layer_field.is_none() {
            by_name.insert(own.to_lowercase(), 0);
            out.layers.push(CadLayer { name: own.clone(), colour: None });
            out.own = Some(0);
        }
        for (at, row) in ds.features.rows().enumerate() {
            crate::progress::check()?;
            if !row.has_geometry() {
                continue;
            }
            let value = look.layer_field.and_then(|field| value_text(row.value(field)));
            let slot = match value {
                Some(value) => match out.by_value.get(&value) {
                    Some(&slot) => slot,
                    None => {
                        if out.by_value.len() >= MAX_LAYERS {
                            let field = look.layer_field.and_then(|f| ds.fields.get(f)).map_or("", |f| f.name.as_str());
                            return Err(DataError::Format(format!(
                                "the field {field} has more than {MAX_LAYERS} different values, too many to be a drawing's layers: give layerField a field that groups the features"
                            )));
                        }
                        let (name, same) = layer_name(&value);
                        if !same {
                            out.renamed += 1;
                            if out.examples.len() < 3 {
                                out.examples.push(format!("'{}' as '{name}'", super::cut(&value, 40)));
                            }
                        }
                        let slot = *by_name.entry(name.to_lowercase()).or_insert(out.layers.len());
                        if slot == out.layers.len() {
                            out.layers.push(CadLayer { name, colour: None });
                        } else {
                            out.merged += 1;
                        }
                        out.by_value.insert(value, slot);
                        slot
                    }
                },
                None => {
                    out.without += usize::from(look.layer_field.is_some());
                    let slot = *by_name.entry(own.to_lowercase()).or_insert(out.layers.len());
                    if slot == out.layers.len() {
                        out.layers.push(CadLayer { name: own.clone(), colour: None });
                    }
                    out.own = Some(slot);
                    slot
                }
            };
            if let Some(layer) = out.layers.get_mut(slot).filter(|layer| layer.colour.is_none()) {
                layer.colour = look.colour.and_then(|colour| colour(at));
            }
        }
        Ok(out)
    }

    /// The layer of a feature whose value in the layer field is `value`.
    fn of_value(&self, value: Option<String>) -> Option<&CadLayer> {
        let slot = value.map_or(self.own, |value| self.by_value.get(&value).copied())?;
        self.layers.get(slot)
    }

    /// What the drawing says of them.
    fn notes(&self, ds: &Dataset, look: &DxfLook<'_>, target: &str) -> Vec<Note> {
        let mut notes = Vec::new();
        let field = look.layer_field.and_then(|f| ds.fields.get(f)).map_or("", |f| f.name.as_str());
        let (own, same) = layer_name(&ds.name);
        if look.layer_field.is_none() && !same {
            notes.push(format!("{target}: a DXF layer can't be named '{}': it is '{own}'", super::cut(&ds.name, 80)));
        }
        if self.renamed > 0 {
            let more = if self.renamed > self.examples.len() { ", and others" } else { "" };
            notes.push(format!(
                "{target}: {} value(s) of {field} can't name a DXF layer as they are: {}{more}",
                self.renamed,
                self.examples.join(", ")
            ));
        }
        if self.merged > 0 {
            notes.push(format!(
                "{target}: {} value(s) of {field} are on the DXF layer of another value, as its name is the same there (capital and small letters are the same)",
                self.merged
            ));
        }
        let mut notes: Vec<Note> = notes.into_iter().map(|text| Note::loss(LossCode::ChangedCadLayer, text)).collect();
        if self.without > 0
            && let Some(layer) = self.of_value(None)
        {
            notes.push(Note::plain(format!(
                "{target}: {} feature(s) have no value in {field}: they are on the DXF layer '{}'",
                self.without, layer.name
            )));
        }
        notes
    }
}

/// `value` as text, `None` for one that is missing or blank.
fn value_text(value: ValueRef<'_>) -> Option<String> {
    if matches!(value, ValueRef::Null) || value.is_non_finite() {
        return None;
    }
    Some(value.to_string()).filter(|text| !text.trim().is_empty())
}

/// `text` as a TEXT holds it, in one line, and whether what it shows is less than `text`: a control
/// character is a space there, `^` and `%%` start a code, so each is written as the code for itself.
/// It is cut where the next character, or its code, would take it past [`MAX_TEXT`].
fn text_line(text: &str) -> (String, bool) {
    let (mut line, mut changed) = (String::new(), false);
    let mut chars = text.trim().chars().peekable();
    while let Some(c) = chars.next() {
        let mut bytes = [0; 4];
        let written = match c {
            '^' => "^ ",
            '%' if chars.next_if_eq(&'%').is_some() => "%%%%%%",
            c if c.is_control() => {
                changed = true;
                " "
            }
            c => c.encode_utf8(&mut bytes),
        };
        if line.len() + written.len() > MAX_TEXT {
            return (line, true);
        }
        line.push_str(written);
    }
    (line, changed)
}

/// The colour of AutoCAD's index `i`, from 1 to 255 (7, drawn black or white, as white).
fn index_colour(i: u8) -> [f64; 3] {
    match i {
        1 => [255.0, 0.0, 0.0],
        2 => [255.0, 255.0, 0.0],
        3 => [0.0, 255.0, 0.0],
        4 => [0.0, 255.0, 255.0],
        5 => [0.0, 0.0, 255.0],
        6 => [255.0, 0.0, 255.0],
        8 => [128.0; 3],
        9 => [192.0; 3],
        250..=254 => [51.0 + 40.75 * f64::from(i - 250); 3],
        0 | 7 | 255 => [255.0; 3],
        // A hue each 15 degrees, in five shades, each one full and one half saturated.
        _ => {
            let (hue, shade) = (f64::from(i / 10 - 1) / 4.0, i % 10);
            let most = match shade / 2 {
                0 => 255.0,
                1 => 165.0,
                2 => 127.0,
                3 => 76.0,
                _ => 38.0,
            };
            let least = if shade % 2 == 0 { 0.0 } else { most / 2.0 };
            // How far each of red, green and blue is from the hue, in sixths of the circle.
            [0.0, 2.0, 4.0].map(|at: f64| {
                let apart = (hue - at).abs();
                let share = (2.0 - apart.min(6.0 - apart)).clamp(0.0, 1.0);
                least + (most - least) * share
            })
        }
    }
}

/// [`index_colour`] of each index, worked out once: every colour written is compared with them all.
static INDEX_COLOURS: LazyLock<[[f64; 3]; 256]> = LazyLock::new(|| {
    let mut next = 0..=u8::MAX;
    [(); 256].map(|()| next.next().map_or([0.0; 3], index_colour))
});

/// The index of AutoCAD's colour nearest to `colour`, for a program that doesn't read the colour
/// itself. A grey is taken among the greys, black being the colour drawn black or white.
fn nearest_index(colour: [u8; 3]) -> u8 {
    let [r, g, b] = colour.map(f64::from);
    let (most, least) = (r.max(g).max(b), r.min(g).min(b));
    if most < 26.0 {
        return 7;
    }
    let grey = most - least < 16.0;
    let colours = &*INDEX_COLOURS;
    let apart = |i: u8| {
        let [x, y, z] = colours.get(usize::from(i)).copied().unwrap_or_default();
        (x - r).powi(2) + (y - g).powi(2) + (z - b).powi(2)
    };
    let greys = |i: &u8| matches!(i, 7..=9 | 250..=254);
    (1..=254).filter(|i| !grey || greys(i)).min_by(|a, b| apart(*a).total_cmp(&apart(*b))).unwrap_or(7)
}

/// A file being written a group at a time: a code's line, then its value's.
struct Groups<W: Write> {
    out: W,
    handle: u64,
}

/// What a feature's entities are written on.
struct On<'a> {
    layer: &'a CadLayer,
    /// Its colour, when it isn't the layer's.
    colour: Option<[u8; 3]>,
}

impl<W: Write> Groups<W> {
    fn put(&mut self, code: u16, value: impl Display) -> std::io::Result<()> {
        write!(self.out, "{code}\r\n{value}\r\n")
    }

    /// A number, its shortest digits that read back as the same one.
    fn real(&mut self, code: u16, value: f64) -> std::io::Result<()> {
        write!(self.out, "{code}\r\n{value:?}\r\n")
    }

    fn at(&mut self, code: u16, place: Coord) -> std::io::Result<()> {
        self.real(code, place.x)?;
        self.real(code + 10, place.y)
    }

    fn colour(&mut self, colour: [u8; 3]) -> std::io::Result<()> {
        let [r, g, b] = colour.map(u32::from);
        self.put(62, nearest_index(colour))?;
        self.put(420, r << 16 | g << 8 | b)
    }

    /// The start of a table of `count` entries.
    fn table(&mut self, name: &str, handle: u64, count: usize) -> std::io::Result<()> {
        self.put(0, "TABLE")?;
        self.put(2, name)?;
        self.put(5, format_args!("{handle:X}"))?;
        self.put(330, 0)?;
        self.put(100, "AcDbSymbolTable")?;
        self.put(70, count)
    }

    /// The start of an entry of the table `of`, up to its name.
    fn entry(&mut self, kind: &str, class: &str, handle: u64, of: u64, name: &str) -> std::io::Result<()> {
        self.put(0, kind)?;
        self.put(if kind == "DIMSTYLE" { 105 } else { 5 }, format_args!("{handle:X}"))?;
        self.put(330, format_args!("{of:X}"))?;
        self.put(100, "AcDbSymbolTableRecord")?;
        self.put(100, class)?;
        self.put(2, name)
    }

    /// The start of an entity on `on`, up to its own class; its handle.
    fn entity(&mut self, kind: &str, owner: u64, on: &On<'_>) -> std::io::Result<u64> {
        let handle = self.handle;
        self.handle += 1;
        self.put(0, kind)?;
        self.put(5, format_args!("{handle:X}"))?;
        self.put(330, format_args!("{owner:X}"))?;
        self.put(100, "AcDbEntity")?;
        self.put(8, &on.layer.name)?;
        if let Some(colour) = on.colour {
            self.colour(colour)?;
        }
        Ok(handle)
    }

    fn point(&mut self, on: &On<'_>, place: Coord, height: Option<f64>) -> std::io::Result<()> {
        self.entity("POINT", MODEL, on)?;
        self.put(100, "AcDbPoint")?;
        self.at(10, place)?;
        self.real(30, height.unwrap_or(0.0))
    }

    /// A line through `places`, back to the first when `closed`: flat, or through their heights when
    /// any has one.
    fn polyline(&mut self, on: &On<'_>, places: &[(Coord, Option<f64>)], closed: bool) -> std::io::Result<()> {
        let closed = u8::from(closed);
        if places.iter().all(|(_, height)| height.is_none()) {
            self.entity("LWPOLYLINE", MODEL, on)?;
            self.put(100, "AcDbPolyline")?;
            self.put(90, places.len())?;
            self.put(70, closed)?;
            self.real(43, 0.0)?;
            return places.iter().try_for_each(|(place, _)| self.at(10, *place));
        }
        let line = self.entity("POLYLINE", MODEL, on)?;
        self.put(100, "AcDb3dPolyline")?;
        self.put(66, 1)?;
        self.at(10, Coord::new(0.0, 0.0))?;
        self.real(30, 0.0)?;
        self.put(70, 8 | closed)?;
        for (place, height) in places {
            self.entity("VERTEX", line, on)?;
            self.put(100, "AcDbVertex")?;
            self.put(100, "AcDb3dPolylineVertex")?;
            self.at(10, *place)?;
            // A vertex without a height is written without one, as the export says.
            if let Some(height) = height {
                self.real(30, *height)?;
            }
            self.put(70, 32)?;
        }
        self.entity("SEQEND", line, on)?;
        Ok(())
    }

    /// `text` centred on `place`.
    fn text(&mut self, on: &On<'_>, place: Coord, size: f64, text: &str) -> std::io::Result<()> {
        self.entity("TEXT", MODEL, on)?;
        self.put(100, "AcDbText")?;
        self.at(10, place)?;
        self.real(30, 0.0)?;
        self.real(40, size)?;
        self.put(1, text)?;
        self.put(72, 1)?;
        self.at(11, place)?;
        self.real(31, 0.0)?;
        self.put(100, "AcDbText")?;
        self.put(73, 2)
    }

    /// Everything before the entities: the header, the tables and the two blocks every drawing has.
    fn head(&mut self, layers: &[CadLayer], crs: Crs, view: &Extent, next_handle: u64) -> std::io::Result<()> {
        self.put(0, "SECTION")?;
        self.put(2, "HEADER")?;
        self.put(9, "$ACADVER")?;
        self.put(1, "AC1021")?;
        self.put(9, "$DWGCODEPAGE")?;
        self.put(3, "ANSI_1252")?;
        self.put(9, "$HANDSEED")?;
        self.put(5, format_args!("{next_handle:X}"))?;
        self.put(9, "$INSUNITS")?;
        self.put(70, units(crs))?;
        self.put(9, "$MEASUREMENT")?;
        self.put(70, 1)?;
        for (name, [x, y]) in [("$EXTMIN", [view.min_x, view.min_y]), ("$EXTMAX", [view.max_x, view.max_y])] {
            self.put(9, name)?;
            self.at(10, Coord::new(x, y))?;
            self.real(30, 0.0)?;
        }
        self.put(0, "ENDSEC")?;
        self.put(0, "SECTION")?;
        self.put(2, "CLASSES")?;
        self.put(0, "ENDSEC")?;
        self.put(0, "SECTION")?;
        self.put(2, "TABLES")?;
        self.view(view)?;
        self.table("LTYPE", LTYPES, 3)?;
        for (handle, name) in [(0xB, "ByBlock"), (0xC, "ByLayer"), (0xD, "Continuous")] {
            self.entry("LTYPE", "AcDbLinetypeTableRecord", handle, LTYPES, name)?;
            self.put(70, 0)?;
            self.put(3, "")?;
            self.put(72, 65)?;
            self.put(73, 0)?;
            self.real(40, 0.0)?;
        }
        self.put(0, "ENDTAB")?;
        // Every drawing has a layer 0.
        let zero = (!layers.iter().any(|layer| layer.name == "0")).then_some(CadLayer { name: "0".into(), colour: None });
        self.table("LAYER", LAYERS, layers.len() + usize::from(zero.is_some()))?;
        for (handle, layer) in zero.iter().map(|layer| (LAYER_ZERO, layer)).chain((FIRST..).zip(layers)) {
            self.entry("LAYER", "AcDbLayerTableRecord", handle, LAYERS, &layer.name)?;
            self.put(70, 0)?;
            match layer.colour {
                Some(colour) => self.colour(colour)?,
                None => self.put(62, 7)?,
            }
            self.put(6, "Continuous")?;
        }
        self.put(0, "ENDTAB")?;
        self.table("STYLE", STYLES, 1)?;
        self.entry("STYLE", "AcDbTextStyleTableRecord", 0xE, STYLES, "Standard")?;
        self.put(70, 0)?;
        self.real(40, 0.0)?;
        self.real(41, 1.0)?;
        self.real(50, 0.0)?;
        self.put(71, 0)?;
        self.real(42, 2.5)?;
        // A font with the letters of most languages, unlike the one used where none is named.
        self.put(3, "arial.ttf")?;
        self.put(4, "")?;
        self.put(0, "ENDTAB")?;
        for (name, handle) in [("VIEW", VIEWS), ("UCS", UCSS)] {
            self.table(name, handle, 0)?;
            self.put(0, "ENDTAB")?;
        }
        self.table("APPID", APPIDS, 1)?;
        self.entry("APPID", "AcDbRegAppTableRecord", 0xF, APPIDS, "ACAD")?;
        self.put(70, 0)?;
        self.put(0, "ENDTAB")?;
        self.table("DIMSTYLE", DIMSTYLES, 1)?;
        self.put(100, "AcDbDimStyleTable")?;
        self.entry("DIMSTYLE", "AcDbDimStyleTableRecord", 0x10, DIMSTYLES, "Standard")?;
        self.put(70, 0)?;
        self.put(0, "ENDTAB")?;
        self.table("BLOCK_RECORD", BLOCK_RECORDS, 2)?;
        for (handle, name) in [(MODEL, "*Model_Space"), (PAPER, "*Paper_Space")] {
            self.entry("BLOCK_RECORD", "AcDbBlockTableRecord", handle, BLOCK_RECORDS, name)?;
            self.put(340, 0)?;
        }
        self.put(0, "ENDTAB")?;
        self.put(0, "ENDSEC")?;
        self.put(0, "SECTION")?;
        self.put(2, "BLOCKS")?;
        for (handle, owner, name) in [(0x13, MODEL, "*Model_Space"), (0x15, PAPER, "*Paper_Space")] {
            for (at, kind, class) in [(handle, "BLOCK", "AcDbBlockBegin"), (handle + 1, "ENDBLK", "AcDbBlockEnd")] {
                self.put(0, kind)?;
                self.put(5, format_args!("{at:X}"))?;
                self.put(330, format_args!("{owner:X}"))?;
                self.put(100, "AcDbEntity")?;
                if owner == PAPER {
                    self.put(67, 1)?;
                }
                self.put(8, "0")?;
                self.put(100, class)?;
                if kind == "BLOCK" {
                    self.put(2, name)?;
                    self.put(70, 0)?;
                    self.at(10, Coord::new(0.0, 0.0))?;
                    self.real(30, 0.0)?;
                    self.put(3, name)?;
                    self.put(1, "")?;
                }
            }
        }
        self.put(0, "ENDSEC")?;
        self.put(0, "SECTION")?;
        self.put(2, "ENTITIES")
    }

    /// The view a program opens the drawing at: all of `view`.
    fn view(&mut self, view: &Extent) -> std::io::Result<()> {
        // Of the program's window, width to height; only how much is shown around depends on it.
        const ASPECT: f64 = 1.5;
        let height = view.height().max(view.width() / ASPECT) * 1.1;
        self.table("VPORT", VPORTS, 1)?;
        self.entry("VPORT", "AcDbViewportTableRecord", 0xA, VPORTS, "*Active")?;
        self.put(70, 0)?;
        for (code, x, y) in [(10, 0.0, 0.0), (11, 1.0, 1.0), (12, view.center().x, view.center().y)] {
            self.at(code, Coord::new(x, y))?;
        }
        for (code, x, y) in [(13, 0.0, 0.0), (14, 10.0, 10.0), (15, 10.0, 10.0), (16, 0.0, 0.0), (17, 0.0, 0.0)] {
            self.at(code, Coord::new(x, y))?;
            match code {
                16 => self.real(36, 1.0)?,
                17 => self.real(37, 0.0)?,
                _ => {}
            }
        }
        for (code, value) in
            [(40, if height > 0.0 { height } else { 100.0 }), (41, ASPECT), (42, 50.0), (43, 0.0), (44, 0.0), (50, 0.0), (51, 0.0)]
        {
            self.real(code, value)?;
        }
        for (code, value) in [(71, 0), (72, 1000), (73, 1), (74, 3), (75, 0), (76, 0), (77, 0), (78, 0)] {
            self.put(code, value)?;
        }
        self.put(0, "ENDTAB")
    }

    /// Everything after the entities.
    fn foot(&mut self) -> std::io::Result<()> {
        self.put(0, "ENDSEC")?;
        self.put(0, "SECTION")?;
        self.put(2, "OBJECTS")?;
        for (handle, owner) in [(ROOT, 0), (GROUPS, ROOT)] {
            self.put(0, "DICTIONARY")?;
            self.put(5, format_args!("{handle:X}"))?;
            self.put(330, format_args!("{owner:X}"))?;
            self.put(100, "AcDbDictionary")?;
            self.put(281, 1)?;
            if handle == ROOT {
                self.put(3, "ACAD_GROUP")?;
                self.put(350, format_args!("{GROUPS:X}"))?;
            }
        }
        self.put(0, "ENDSEC")?;
        self.put(0, "EOF")?;
        self.out.flush()
    }
}

/// The code of the unit of `crs`'s coordinates, 0 (none) for one that DXF has no code for, such as
/// the US survey foot: a wrong one would scale the drawing where it is inserted in another.
fn units(crs: Crs) -> u8 {
    let metres = crs.metres_per_unit();
    [(1.0, 6), (0.3048, 2), (1000.0, 7), (0.01, 5), (0.001, 4)]
        .into_iter()
        .find(|(unit, _)| (metres - unit).abs() < unit * 1e-9)
        .map_or(0, |(_, code)| code)
}

/// What a drawing of a layer holds as something else, or not at all.
#[derive(Default)]
struct Tally {
    /// Features with nothing to draw.
    left_out: usize,
    /// Vertices without a place, and the lines and rings left with too few to draw.
    vertices: usize,
    parts: usize,
    /// Features of several parts, and polygons.
    several: usize,
    polygons: usize,
    /// Features with a height, and those with a point or a whole line without one, which is drawn at 0.
    raised: usize,
    at_zero: usize,
    /// Texts cut or put in one line, and those without a place.
    texts: usize,
    unplaced_texts: usize,
}

impl Tally {
    fn notes(&self, ds: &Dataset, look: &DxfLook<'_>, target: &str) -> Vec<Note> {
        let mut notes = Vec::new();
        let mut say = |code: LossCode, text: String| notes.push(Note::loss(code, format!("{target}: {text}")));
        let drawn = [look.layer_field, look.text_field];
        let lost: Vec<&str> =
            ds.fields.iter().enumerate().filter(|(at, _)| !drawn.contains(&Some(*at))).map(|(_, f)| f.name.as_str()).collect();
        if !lost.is_empty() {
            let mut names = lost.iter().take(5).copied().collect::<Vec<_>>().join(", ");
            if lost.len() > 5 {
                let _ = write!(names, " and {} more", lost.len() - 5);
            }
            say(LossCode::DroppedColumn, format!("{} field(s) aren't written, as a drawing has no attribute table: {names}", lost.len()));
        }
        if self.polygons > 0 {
            say(
                LossCode::ChangedCadEntities,
                format!("{} polygon feature(s) are written as their outlines: a closed polyline for each ring, holes too", self.polygons),
            );
        }
        if self.several > 0 {
            say(
                LossCode::ChangedCadEntities,
                format!("{} feature(s) of several parts are written as an entity for each part, which nothing ties together", self.several),
            );
        }
        if self.raised > 0 && self.at_zero > 0 {
            say(
                LossCode::ChangedCadEntities,
                format!(
                    "{} feature(s) have a point or a line without a height where others have one: a drawing puts those at height 0",
                    self.at_zero
                ),
            );
        }
        if self.vertices > 0 || self.parts > 0 {
            say(
                LossCode::DroppedGeometry,
                format!(
                    "{} vertices with a missing or infinite coordinate are left out, and {} line(s) or ring(s) with too few vertices to draw",
                    self.vertices, self.parts
                ),
            );
        }
        if self.texts > 0 {
            say(
                LossCode::ChangedCut,
                format!("{} text(s) are cut to {MAX_TEXT} bytes or have their line breaks written as spaces", self.texts),
            );
        }
        if self.unplaced_texts > 0 {
            say(LossCode::DroppedValue, format!("{} text(s) are left out, as their features have no label point", self.unplaced_texts));
        }
        notes
    }
}

/// The UTM zone of `place`, in longitude/latitude, or the polar system past the zones' ends.
fn zone_of(place: Coord) -> String {
    if place.y > 84.0 {
        return "EPSG:32661 (WGS 84 / UPS North)".into();
    }
    if place.y < -80.0 {
        return "EPSG:32761 (WGS 84 / UPS South)".into();
    }
    let zone = ((place.x + 180.0) / 6.0).floor().rem_euclid(60.0) as u32 + 1;
    let (from, side) = if place.y < 0.0 { (32_700, 'S') } else { (32_600, 'N') };
    format!("EPSG:{} (WGS 84 / UTM zone {zone}{side})", from + zone)
}

/// Refuses a layer a drawing can't be made of: one without geometry, or written in `crs` when that is
/// in degrees, or in metres from the Earth's centre.
fn check(ds: &Dataset, crs: Crs) -> Result<()> {
    if ds.geometry_type == GeometryType::None && !ds.features.rows().any(|row| row.has_geometry()) {
        return Err(DataError::Format(format!("{} has no geometry, and a drawing (.dxf) holds nothing else", ds.name)));
    }
    if !crs.is_geographic() && !crs.is_geocentric() {
        return Ok(());
    }
    let centre = ds.lonlat_extent_checked().ok().filter(|e| !e.is_empty() && !ds.crs.is_some_and(Crs::is_planetary)).map(|e| e.center());
    let such =
        centre.filter(|c| c.is_finite()).map_or(String::new(), |c| format!(", such as {}, the zone of the layer's centre", zone_of(c)));
    Err(DataError::Format(format!(
        "a drawing (.dxf) needs projected coordinates, and {} isn't projected: project the layer, or give a projected \"crs\"{such}",
        crs.label()
    )))
}

/// The box of `ds` in the drawing, near enough to open it at and to size its texts by.
fn drawn_extent(ds: &Dataset, placing: &Placing<'_>) -> Extent {
    let held = ds.extent();
    let drawn = if held.is_empty() { held } else { placing.to.map_or(held, |to| to.extent(&held)) };
    if [drawn.min_x, drawn.min_y, drawn.max_x, drawn.max_y].iter().all(|v| v.is_finite()) && !drawn.is_empty() {
        drawn
    } else {
        Extent { min_x: 0.0, min_y: 0.0, max_x: 0.0, max_y: 0.0 }
    }
}

/// The height of the texts of a drawing of `extent`: about a two-hundredth of its longer side, to one
/// digit.
fn text_size(extent: &Extent) -> f64 {
    let size = extent.width().max(extent.height()) / 200.0;
    if size.is_nan() || size <= 0.0 {
        return 2.5;
    }
    let digit = 10f64.powf(size.log10().floor());
    (size / digit).round().max(1.0) * digit
}

/// Writes `ds`'s rows to `out`, each put in `crs` by `placing` as it is reached. Gives how many
/// features are left out, and, given a `target` to name, what to say.
fn draw(
    ds: &Dataset,
    crs: Crs,
    look: &DxfLook<'_>,
    placing: &mut Placing<'_>,
    out: &mut (dyn Write + Send),
    target: Option<&str>,
) -> Result<(usize, Vec<Note>)> {
    check(ds, crs)?;
    let layers = CadLayers::of(ds, look)?;
    // One handle at most for each vertex, each line of two or more, its end, and each text.
    let entities = ds.features.rows().map(|row| row.coord_count() as u64 * 2 + 1).sum::<u64>();
    let first = FIRST + layers.layers.len() as u64;
    let extent = drawn_extent(ds, placing);
    let size = text_size(&extent);
    let mut file = Groups { out: std::io::BufWriter::new(out), handle: first };
    file.head(&layers.layers, crs, &extent, first + entities)?;
    let mut tally = Tally::default();
    let mut at = 0;
    placing.visit(ds, &mut |features| {
        for feature in features {
            crate::progress::step(1)?;
            let row = feature.as_row();
            let here = at;
            at += 1;
            let geometry = row.geometry();
            let layer = look.layer_field.and_then(|field| value_text(row.value(field)));
            let (Some(geometry), Some(layer)) = (geometry.as_deref(), layers.of_value(layer)) else {
                tally.left_out += 1;
                continue;
            };
            let colour = look.colour.and_then(|colour| colour(here)).filter(|colour| layer.colour != Some(*colour));
            let on = On { layer, colour };
            if !entities_of(&mut file, &on, geometry, row.zm_lists().0, &mut tally)? {
                tally.left_out += 1;
                continue;
            }
            let Some(text) = look.text_field.and_then(|field| value_text(row.value(field))) else { continue };
            match geometry.label_point().filter(|place| place.is_finite()) {
                Some(place) => {
                    let (line, changed) = text_line(&text);
                    tally.texts += usize::from(changed);
                    file.text(&on, place, size, &line)?;
                }
                None => tally.unplaced_texts += 1,
            }
        }
        Ok(())
    })?;
    file.foot()?;
    let notes = target.map_or(Vec::new(), |target| {
        let mut notes = tally.notes(ds, look, target);
        notes.extend(layers.notes(ds, look, target));
        notes
    });
    Ok((tally.left_out, notes))
}

/// Writes the entities of a feature's `geometry`, with the heights `z` of its vertices; whether there
/// was any to write.
fn entities_of<W: Write>(file: &mut Groups<W>, on: &On<'_>, geometry: &Geometry, z: Option<&[f64]>, tally: &mut Tally) -> Result<bool> {
    let mut vertex = 0;
    let mut placed = |coord: &Coord| {
        let height = z.and_then(|z| z.get(vertex)).copied().filter(|z| z.is_finite());
        vertex += 1;
        (*coord, height)
    };
    let mut written = 0usize;
    let mut at_zero = false;
    let mut points = |file: &mut Groups<W>, coords: &[Coord], tally: &mut Tally| -> Result<()> {
        for coord in coords {
            let (place, height) = placed(coord);
            if place.is_finite() {
                file.point(on, place, height)?;
                at_zero |= height.is_none();
                written += 1;
            } else {
                tally.vertices += 1;
            }
        }
        Ok(())
    };
    match geometry {
        Geometry::Point(place) => points(file, std::slice::from_ref(place), tally)?,
        Geometry::MultiPoint(places) => points(file, places, tally)?,
        Geometry::Line(_) | Geometry::Polygon(_) => {
            let closed = matches!(geometry, Geometry::Polygon(_));
            let parts: Vec<&Vec<Coord>> = match geometry {
                Geometry::Line(parts) => parts.iter().collect(),
                Geometry::Polygon(polygons) => polygons.iter().flatten().collect(),
                _ => Vec::new(),
            };
            for part in parts {
                crate::progress::check()?;
                let mut places: Vec<_> = part.iter().map(&mut placed).collect();
                let all = places.len();
                places.retain(|(place, _)| place.is_finite());
                tally.vertices += all - places.len();
                // A closed polyline goes back to its first vertex by itself.
                if closed && places.len() > 1 && places.first().map(|p| p.0) == places.last().map(|p| p.0) {
                    places.pop();
                }
                if places.len() < if closed { 3 } else { 2 } {
                    tally.parts += 1;
                    continue;
                }
                file.polyline(on, &places, closed)?;
                at_zero |= places.iter().all(|(_, height)| height.is_none());
                written += 1;
            }
        }
    }
    if written > 0 {
        let parts = match geometry {
            Geometry::Point(_) => 1,
            Geometry::MultiPoint(_) | Geometry::Line(_) => written,
            Geometry::Polygon(polygons) => polygons.len(),
        };
        tally.raised += usize::from(z.is_some_and(|z| z.iter().any(|z| z.is_finite())));
        tally.at_zero += usize::from(at_zero);
        tally.several += usize::from(parts > 1);
        tally.polygons += usize::from(matches!(geometry, Geometry::Polygon(_)));
    }
    Ok(written > 0)
}

/// [`draw`] as the format table's writer, in the look of [`DxfLook::default`].
pub(crate) fn dxf(
    ds: &Dataset,
    crs: Crs,
    _: ParquetLayout,
    placing: &mut Placing<'_>,
    out: &mut (dyn Write + Send),
    target: Option<&str>,
) -> Result<(usize, Vec<Note>)> {
    draw(ds, crs, &DxfLook::default(), placing, out, target)
}

/// Draws `ds` in `crs` by `write`, which is given how its rows are put there; what it gives, what to
/// say and the layer's box in longitude/latitude.
fn placed<T>(
    ds: &Dataset,
    crs: Crs,
    target: &str,
    write: impl FnOnce(&mut Placing<'_>) -> Result<(T, usize, Vec<Note>)>,
) -> Result<(T, usize, Vec<Note>, Extent)> {
    let to;
    let mut placing = Placing::held();
    if crs != ds.coord_crs() {
        // A local engineering drawing is written only in its own metres (#1971), and one that can't
        // be drawn says why before it is converted.
        check(ds, crs)?;
        ds.engineering_line(crs).map_err(DataError::Format)?;
        to = export_conversion(ds, crs, ZmHeld::of("dxf"))?;
        placing = Placing::converting(&to, true);
    }
    // Before the file is there, so that Cancel never discards one.
    let lonlat = lonlat_extent_placed(ds, crs, None)?;
    crate::progress::begin(ds.features.len());
    let (made, left_out, mut notes) = write(&mut placing)?;
    notes.splice(..0, unplaced_export_note(target, &ds.name, placing.unplaced, crs));
    Ok((made, left_out, notes, lonlat))
}

/// Writes `ds` as the drawing `path`, in `crs` and as `look` says. As [`super::write_path_placed`],
/// it gives what to say and the layer's box in longitude/latitude.
pub fn write_dxf(ds: &Dataset, path: &Path, crs: Crs, look: &DxfLook<'_>) -> Result<(PathWritten, Extent)> {
    let target = path.to_string_lossy();
    let ((), left_out, notes, lonlat) = placed(ds, crs, &target, |placing| {
        super::write_atomic_with(path, |file| draw(ds, crs, look, placing, file, Some(&target)))
            .map(|(left_out, notes)| ((), left_out, notes))
    })?;
    Ok((PathWritten { left_out, table: None, notes, declaration_changes: DeclarationChanges::Unchanged }, lonlat))
}

/// [`write_dxf`] for a download named `target`, refused as soon as it would pass `limit`: what
/// [`super::write_bytes_noted_within`] gives.
pub fn dxf_within(ds: &Dataset, target: &str, crs: Crs, look: &DxfLook<'_>, limit: &Limit) -> Result<(Vec<u8>, usize, Vec<Note>, Extent)> {
    placed(ds, crs, target, |placing| {
        let mut out = limit.buffer();
        let made = draw(ds, crs, look, placing, &mut out, Some(target));
        limit.whole(made.map(|(left_out, notes)| (out.into_inner(), left_out, notes)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_colour_has_the_nearest_index() {
        for (colour, index) in [
            ([255, 0, 0], 1),
            ([0, 0, 255], 5),
            ([255, 255, 255], 7),
            ([0, 0, 0], 7),
            ([128, 128, 128], 8),
            ([255, 127, 0], 30),
            ([0, 76, 0], 96),
            ([74, 144, 217], 143),
        ] {
            assert_eq!(nearest_index(colour), index, "{colour:?}");
        }
    }

    #[test]
    fn the_zone_is_that_of_the_place() {
        for (x, y, code) in
            [(9.0, 47.0, 32632), (-180.0, 1.0, 32601), (180.0, 1.0, 32601), (-42.9, -20.8, 32723), (0.0, 85.0, 32661), (0.0, -81.0, 32761)]
        {
            assert!(zone_of(Coord::new(x, y)).starts_with(&format!("EPSG:{code} ")), "{x} {y}: {}", zone_of(Coord::new(x, y)));
        }
    }

    #[test]
    fn a_name_has_only_what_a_drawing_allows() {
        assert_eq!(layer_name("Água 東京"), ("Água 東京".into(), true));
        assert_eq!(layer_name(" a/b:c\n"), ("a_b_c".into(), false));
        assert_eq!(layer_name(&"x".repeat(300)).0.len(), 255);
        assert_eq!(text_line("50%%\r\nx^2"), ("50%%%%%%  x^ 2".into(), true));
        // Cut by the bytes written, between two characters and never inside a code.
        for (one, written) in [("a", "a"), ("é", "é"), ("東", "東"), ("^", "^ "), ("%%", "%%%%%%")] {
            let fits = MAX_TEXT / written.len();
            assert_eq!(text_line(&one.repeat(fits)), (written.repeat(fits), false));
            assert_eq!(text_line(&one.repeat(fits + 1)), (written.repeat(fits), true));
        }
    }
}

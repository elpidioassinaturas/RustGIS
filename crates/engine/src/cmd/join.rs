//! Joins kept on a layer (#4161): `layer.addJoin`, `layer.removeJoin`, `layer.removeAllJoins`,
//! and working their columns out again when either side changes ([`Session::refresh_joins`]).

use std::sync::Weak;

use rustgis_analysis::{DuplicateStrategy, JoinFieldOptions, JoinFieldReport, join_field};
use rustgis_data::{Dataset, Features, Field};
use rustgis_map::Layer;
use rustgis_map::join::{Applied, Join, MAX_JOINS};
use serde_json::{Value, json};

use super::{need_feature_layer, ps};
use crate::project::{Project, Table};
use crate::{CmdResult, CommandSpec as C, Session};

const NO_SOURCE: &str = "no other table or layer of the map is named";

/// The memory planned for each joined value while its column is made.
const BYTES_A_VALUE: u64 = 64;

pub(crate) fn commands() -> Vec<C> {
    vec![
        C::new("layer.addJoin", "Add Join", "Data › Data Design", add)
            .roles(&[])
            .effects(crate::policy::Effects::NONE)
            .when(need_feature_layer)
            .params(r#"{"layer"?: name|id, "field": the layer's key field, "joinTable": name of a standalone table or of a layer of the map, "joinField"?: its key field (default: "field")} (adds its fields, read-only, as <joinTable>.<field>; kept up to date and saved with the project)"#),
        C::new("layer.removeJoin", "Remove Join", "Data › Data Design", remove)
            .roles(&[])
            .effects(crate::policy::Effects::NONE)
            .when(need_feature_layer)
            .params(r#"{"layer"?: name|id, "name"?: the join's name, as its fields begin (needed when the layer has several)}"#),
        C::new("layer.removeAllJoins", "Remove All Joins", "Data › Data Design", remove_all)
            .roles(&[])
            .effects(crate::policy::Effects::NONE)
            .when(need_feature_layer)
            .params(r#"{"layer"?: name|id}"#),
    ]
}

/// The table or layer a join reads.
struct Source<'a> {
    name: &'a str,
    instance: u64,
    is_table: bool,
    /// Its data as it stands, its own joins included: what says whether it changed.
    shown: &'a Dataset,
    /// The layer, when it is one: a join reads its own data, without its joins.
    layer: Option<&'a Layer>,
}

impl<'a> Source<'a> {
    fn table(t: &'a Table) -> Self {
        Source { name: &t.dataset.name, instance: t.instance_id(), is_table: true, shown: &t.dataset, layer: None }
    }

    fn layer(l: &'a Layer) -> Self {
        Source { name: &l.name, instance: l.instance_id(), is_table: false, shown: &l.dataset, layer: Some(l) }
    }

    fn data(&self) -> std::borrow::Cow<'a, Dataset> {
        self.layer.map_or(std::borrow::Cow::Borrowed(self.shown), Layer::own_dataset)
    }
}

/// The table or layer `join` of the layer `target` names: the one it last read, renamed or not,
/// else the only one of its name.
fn find<'a>(layers: &'a [Layer], tables: &'a [Table], target: &Layer, join: &Join) -> Result<Source<'a>, String> {
    let all = || tables.iter().map(Source::table).chain(layers.iter().filter(|l| l.id != target.id).map(Source::layer));
    let applied = &join.applied;
    let known = all().find(|s| s.instance == applied.from_instance && s.is_table == applied.from_is_table);
    if let Some(known) = known {
        return Ok(known);
    }
    let mut named = all().filter(|s| s.name.eq_ignore_ascii_case(&join.from));
    let name = &join.from;
    let first = named.next().ok_or_else(|| format!("{NO_SOURCE} '{name}'"))?;
    if named.next().is_some() {
        return Err(format!("'{name}' names more than one table or layer: give them different names"));
    }
    Ok(first)
}

/// [`find`], refusing a layer a join can't read from.
fn source<'a>(layers: &'a [Layer], tables: &'a [Table], target: &Layer, join: &Join) -> Result<Source<'a>, String> {
    let found = find(layers, tables, target, join)?;
    let Some(layer) = found.layer else { return Ok(found) };
    let name = &layer.name;
    if layer.is_raster() || layer.is_streamed() {
        return Err(format!("'{name}' is a raster or is read in place, so it can't be joined; export it to a layer first"));
    }
    // Two layers joining each other would be worked out again without end.
    let mut seen = vec![layer.id];
    let mut next = 0;
    while let Some(reader) = seen.get(next).and_then(|id| layers.iter().find(|l| l.id == *id)) {
        for join in reader.joins.iter().take(MAX_JOINS) {
            let Ok(Source { layer: Some(read), .. }) = find(layers, tables, reader, join) else { continue };
            if read.id == target.id {
                return Err(format!("'{name}' joins '{}' itself, directly or through other layers", target.name));
            }
            if !seen.contains(&read.id) {
                seen.push(read.id);
            }
        }
        next += 1;
    }
    Ok(found)
}

/// Why a layer can't have joins.
fn unjoinable(layer: &Layer) -> Option<String> {
    let name = &layer.name;
    if layer.is_streamed() {
        Some(format!("'{name}' is read in place, so it can't have joins; export it to a layer first"))
    } else if layer.edit_versions().is_some() {
        Some(format!("'{name}' is edited in a GeoPackage or PostGIS table, and joins aren't supported there yet"))
    } else {
        None
    }
}

/// The joined columns of `join` for the rows of `target`, from the data `from`.
fn joined(target: &Dataset, from: &Dataset, join: &Join) -> Result<(Features, Vec<Field>, JoinFieldReport), String> {
    let cells = (target.features.len() as u64).saturating_mul(from.fields.len().saturating_sub(1) as u64);
    let need = cells.saturating_mul(BYTES_A_VALUE);
    let room = rustgis_data::memory::planned(256 << 20, usize::MAX, 1) as u64;
    if need > room {
        return Err(format!(
            "joining needs about {} MiB, more than the {} MiB planned for it: join a table with fewer fields",
            need >> 20,
            room >> 20
        ));
    }
    let prefix = format!("{}.", join.name);
    for field in &from.fields {
        let name = format!("{prefix}{}", field.name);
        if !field.name.eq_ignore_ascii_case(&join.from_field) && target.field_index(&name).is_some() {
            return Err(format!("the layer already has a field named '{name}'"));
        }
    }
    let options = JoinFieldOptions {
        target_field: &join.field,
        join_field: &join.from_field,
        fields_to_transfer: None,
        prefix: &prefix,
        duplicate_strategy: DuplicateStrategy::First,
        output_name: target.name.clone(),
    };
    let (mut out, report) = join_field(target, from, &options)?;
    let fields = out.fields.split_off(target.fields.len().min(out.fields.len()));
    Ok((out.features, fields, report))
}

/// Puts the columns [`joined`] made on the layer.
fn attach(layer: &mut Layer, applied: &mut Applied, features: Features, fields: Vec<Field>) {
    layer.dataset.features = features;
    applied.fields = fields.iter().map(|f| f.name.clone()).collect();
    layer.dataset.fields.extend(fields);
    applied.failed = None;
}

/// Keeps what `applied` read, so a change to it is seen.
fn remember(applied: &mut Applied, instance: u64, is_table: bool, shown: &Dataset) {
    applied.from_instance = instance;
    applied.from_is_table = is_table;
    applied.from_rows = shown.features.allocation_key();
    applied.from_fields.clone_from(&shown.fields);
}

/// Records the rows every join of the layer is now worked out for.
fn seal(layer: &mut Layer) {
    let rows = layer.dataset.features.allocation_key();
    for join in &mut layer.joins {
        join.applied.rows = rows.clone();
    }
}

/// Whether the columns of `layer`'s joins are no longer what its rows and the joined sides give.
fn stale(layers: &[Layer], tables: &[Table], layer: &Layer) -> bool {
    let rows = layer.dataset.features.allocation_key();
    layer.joins.iter().take(MAX_JOINS).any(|join| {
        let applied = &join.applied;
        !Weak::ptr_eq(&applied.rows, &rows)
            || match source(layers, tables, layer, join) {
                Ok(from) => {
                    !Weak::ptr_eq(&applied.from_rows, &from.shown.features.allocation_key()) || applied.from_fields != from.shown.fields
                }
                Err(why) => applied.failed.as_ref() != Some(&why),
            }
    })
}

/// A warning about keys the joined side repeats.
fn repeated(layer: &str, join: &Join, duplicates: usize) -> String {
    format!("{layer}: join '{}': rows of '{}' repeating a key: {duplicates}; the first row of each key is joined", join.name, join.from)
}

/// Works out every join of the layer at `at` again, adding what is to be said to `said`.
fn apply(layers: &mut [Layer], tables: &[Table], at: usize, said: &mut Vec<String>) {
    let Some(layer) = layers.get_mut(at) else { return };
    layer.detach_joins();
    let count = layer.joins.len();
    if count > MAX_JOINS {
        said.push(format!(
            "{}: only the first {MAX_JOINS} joins are worked out; kept without their fields: {}",
            layer.name,
            count - MAX_JOINS
        ));
    }
    for k in 0..count.min(MAX_JOINS) {
        let Some(layer) = layers.get(at) else { return };
        let Some(join) = layer.joins.get(k) else { return };
        let found = source(layers, tables, layer, join);
        let read = found.as_ref().ok().map(|s| (s.name.to_string(), s.instance, s.is_table, s.shown.clone()));
        let made = found.and_then(|from| match unjoinable(layer) {
            Some(why) => Err(why),
            None => joined(&layer.dataset, &from.data(), join),
        });
        let Some(layer) = layers.get_mut(at) else { return };
        let Some(mut join) = layer.joins.get(k).cloned() else { return };
        if let Some((name, instance, is_table, shown)) = read {
            join.from = name;
            remember(&mut join.applied, instance, is_table, &shown);
        } else {
            // Nothing was read, so the same rows coming back must count as a change.
            join.applied.from_rows = Weak::new();
        }
        match made {
            Ok((features, fields, report)) => {
                attach(layer, &mut join.applied, features, fields);
                if report.duplicate_keys != join.applied.duplicates && report.duplicate_keys > 0 {
                    said.push(repeated(&layer.name, &join, report.duplicate_keys));
                }
                join.applied.duplicates = report.duplicate_keys;
            }
            Err(why) => {
                if join.applied.failed.as_ref() != Some(&why) {
                    said.push(format!("{}: the fields of join '{}' aren't there: {why}", layer.name, join.name));
                    join.applied.failed = Some(why);
                }
            }
        }
        if let Some(slot) = layer.joins.get_mut(k) {
            *slot = join;
        }
    }
    if let Some(layer) = layers.get_mut(at) {
        seal(layer);
    }
}

/// One pass over every layer with joins; whether any was worked out again.
fn refresh_once(project: &mut Project, said: &mut Vec<String>) -> bool {
    let mut changed = false;
    let Project { maps, tables, .. } = project;
    for map in maps {
        for at in 0..map.layers.len() {
            let Some(layer) = map.layers.get(at).filter(|l| !l.joins.is_empty()) else { continue };
            // A rename is followed even where nothing else changed, so a save names it right.
            let names: Vec<Option<String>> =
                layer.joins.iter().map(|j| find(&map.layers, tables, layer, j).ok().map(|s| s.name.to_string())).collect();
            let old = stale(&map.layers, tables, layer);
            if let Some(layer) = map.layers.get_mut(at) {
                for (join, name) in layer.joins.iter_mut().zip(names) {
                    if let Some(name) = name.filter(|_| join.applied.from_instance != 0) {
                        join.from = name;
                    }
                }
            }
            if old {
                apply(&mut map.layers, tables, at, said);
                changed = true;
            }
        }
    }
    changed
}

impl Session {
    /// Works the joined columns out again wherever a layer or a joined side changed (#4161): run
    /// before and after each command, and by the window each frame. Costs a few comparisons a
    /// join when nothing changed.
    pub fn refresh_joins(&mut self) {
        if self.project.maps.iter().all(|m| m.layers.iter().all(|l| l.joins.is_empty())) {
            return;
        }
        let mut said = Vec::new();
        // A layer joined from a layer joined later in the list takes one more pass.
        for _ in 0..MAX_JOINS {
            if !refresh_once(&mut self.project, &mut said) {
                break;
            }
        }
        for text in said {
            self.warn(text);
        }
    }
}

fn add(s: &mut Session, p: &Value) -> CmdResult {
    let id = s.layer_id(p)?;
    let from =
        ps(p, "joinTable").ok_or_else(|| super::required_parameter(p, "joinTable", "joinTable is required (a table's or layer's name)"))?;
    let field = ps(p, "field").ok_or_else(|| super::required_parameter(p, "field", "field is required (text)"))?;
    let from_field = match p.get("joinField") {
        None | Some(Value::Null) => field,
        Some(Value::String(name)) => name,
        Some(_) => return Err("joinField must be a field's name".into()),
    };
    let layer = s.map().layer(id).ok_or("no layer")?;
    if let Some(why) = unjoinable(layer) {
        return Err(why);
    }
    if layer.joins.len() >= MAX_JOINS {
        return Err(format!("'{}' has {MAX_JOINS} joins, the most a layer takes", layer.name));
    }
    let mut join = Join {
        name: String::new(),
        from: from.to_string(),
        field: field.to_string(),
        from_field: from_field.to_string(),
        applied: Applied::default(),
    };
    // The command's refusal carries the code; the notice of a join already kept doesn't.
    let found = source(&s.map().layers, &s.project.tables, layer, &join)
        .map_err(|why| if why.starts_with(NO_SOURCE) { rustgis_data::error::ErrorCode::LayerNotFound.message(why) } else { why })?;
    join.name = found.name.to_string();
    join.from = found.name.to_string();
    if layer.joins.iter().any(|j| j.name.eq_ignore_ascii_case(&join.name)) {
        return Err(format!("'{}' already has a join named '{}'", layer.name, join.name));
    }
    let data = found.data();
    let key = |ds: &Dataset, name: &str| -> Result<String, String> {
        crate::cmd::edit::field_in(&ds.fields, name)?
            .and_then(|i| ds.fields.get(i))
            .map(|f| f.name.clone())
            .ok_or_else(|| rustgis_data::error::ErrorCode::FieldNotFound.message(format!("'{}' has no field named '{name}'", ds.name)))
    };
    join.field = key(&layer.dataset, field)?;
    join.from_field = key(&data, from_field)?;
    if data.fields.len() < 2 {
        return Err(format!("'{}' has no field to join besides its key", join.from));
    }
    let (features, fields, report) = joined(&layer.dataset, &data, &join)?;
    remember(&mut join.applied, found.instance, found.is_table, found.shown);
    join.applied.duplicates = report.duplicate_keys;

    let added: Vec<String> = fields.iter().map(|f| f.name.clone()).collect();
    let layer = s.map_mut().layer_mut(id).ok_or("no layer")?;
    attach(layer, &mut join.applied, features, fields);
    let name = layer.name.clone();
    layer.joins.push(join.clone());
    seal(layer);
    s.notify(
        format!(
            "Joined '{}' to '{name}' on {} = {}: {} of {} rows matched; fields added: {}",
            join.from,
            join.field,
            join.from_field,
            report.matched_records,
            report.total_records,
            added.len()
        ),
        false,
    );
    if report.duplicate_keys > 0 {
        s.warn(repeated(&name, &join, report.duplicate_keys));
    }
    let notes = [report.leading_zero_notice(), report.unmatched_target_notice(), report.unmatched_join_notice(), report.near_miss_notice()];
    for note in notes.into_iter().flatten() {
        s.warn(format!("{name}: join '{}': {note}", join.name));
    }
    Ok(
        json!({"name": join.name, "fields": added, "matched": report.matched_records, "unmatched": report.unmatched_records, "duplicateKeys": report.duplicate_keys}),
    )
}

/// Takes the joins `gone` picks off the layer, and says what went.
fn take_off(s: &mut Session, id: u32, gone: impl Fn(usize) -> bool) -> CmdResult {
    let layer = s.map_mut().layer_mut(id).ok_or("no layer")?;
    let (mut names, mut fields) = (Vec::new(), Vec::new());
    for (_, join) in layer.joins.iter().enumerate().filter(|(i, _)| gone(*i)) {
        names.push(format!("'{}'", join.name));
        fields.extend(join.applied.fields.iter().cloned());
    }
    layer.detach_joins();
    let mut i = 0;
    layer.joins.retain(|_| {
        let keep = !gone(i);
        i += 1;
        keep
    });
    // Symbology, labels and queries are kept, so Undo or the same join again brings them back.
    let kept = serde_json::to_string(&(&layer.renderer, &layer.labels, &layer.definition_query)).unwrap_or_default();
    let still = fields.iter().any(|f| kept.contains(f.as_str()));
    let name = layer.name.clone();
    s.notify(format!("Removed join {} from '{name}'", names.join(", ")), false);
    if still {
        s.warn(format!("{name}: its symbology, labels or definition query still name a removed joined field"));
    }
    Ok(json!({"removed": names.len()}))
}

fn remove(s: &mut Session, p: &Value) -> CmdResult {
    let id = s.layer_id(p)?;
    let layer = s.map().layer(id).ok_or("no layer")?;
    let name = &layer.name;
    if layer.joins.is_empty() {
        return Err(format!("'{name}' has no joins"));
    }
    let listed = || layer.joins.iter().map(|j| format!("'{}'", j.name)).collect::<Vec<_>>().join(", ");
    let at = match p.get("name") {
        None | Some(Value::Null) if layer.joins.len() == 1 => 0,
        None | Some(Value::Null) => return Err(format!("name is required: '{name}' has the joins {}", listed())),
        Some(Value::String(join)) => layer
            .joins
            .iter()
            .position(|j| j.name.eq_ignore_ascii_case(join))
            .ok_or_else(|| format!("'{name}' has no join named '{join}'; it has {}", listed()))?,
        Some(_) => return Err("name must be a join's name".into()),
    };
    take_off(s, id, |i| i == at)
}

fn remove_all(s: &mut Session, p: &Value) -> CmdResult {
    let id = s.layer_id(p)?;
    let layer = s.map().layer(id).ok_or("no layer")?;
    if layer.joins.is_empty() {
        let name = layer.name.clone();
        s.notify(format!("'{name}' has no joins"), false);
        return Ok(json!({"removed": 0}));
    }
    take_off(s, id, |_| true)
}

/// Refuses an edit command that would write a joined field (#4161).
pub(crate) fn refuse_write(s: &Session, command: &str, p: &Value) -> Result<(), String> {
    const FIELD: [&str; 7] = [
        "edit.setValue",
        "edit.calculateField",
        "edit.calculateGeometry",
        "edit.deleteField",
        "edit.convertField",
        "edit.fieldAlias",
        "edit.fieldTimeZone",
    ];
    if !command.starts_with("edit.") || p.get("table").is_some_and(|t| !t.is_null()) {
        return Ok(());
    }
    let Some(layer) = s.layer_id(p).ok().and_then(|id| s.map().layer(id)).filter(|l| !l.joins.is_empty()) else { return Ok(()) };
    let named = ps(p, "field").filter(|_| FIELD.contains(&command));
    let attributes = p.get("attributes").and_then(Value::as_object).into_iter().flatten().map(|(k, _)| k.as_str());
    for name in named.into_iter().chain(attributes) {
        let fields = &layer.dataset.fields;
        let field = crate::cmd::edit::field_in(fields, name).ok().flatten().and_then(|i| fields.get(i));
        if let Some(field) = field
            && let Some(join) = layer.joined_by(&field.name)
        {
            return Err(format!(
                "'{}' comes from the join '{join}' and is read-only: edit the joined table or layer, or remove the join",
                field.name
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use crate::Session;
    use crate::project::Project;

    /// A folder of the test's own, removed when it ends.
    struct Folder(std::path::PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("rustgis-4161-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Folder(path)
        }

        fn file(&self, name: &str) -> String {
            self.0.join(name).to_string_lossy().into_owned()
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    const AREAS: &str = r#"{"type":"FeatureCollection","features":[
{"type":"Feature","properties":{"code":1,"kind":"a"},"geometry":{"type":"Point","coordinates":[-70.0,-33.0]}},
{"type":"Feature","properties":{"code":2,"kind":"b"},"geometry":{"type":"Point","coordinates":[-70.1,-33.0]}},
{"type":"Feature","properties":{"code":3,"kind":"c"},"geometry":{"type":"Point","coordinates":[-70.2,-33.0]}}]}"#;
    const CENSUS: &str = "code,people\n1,120\n2,45\n2,99\n9,7\n";

    /// A point layer "areas" (codes 1 to 3) and a table "census" (1, 2 twice, 9).
    fn session() -> Session {
        let mut s = Session::new(Project::default());
        s.run("layer.addDataText", &json!({"fileName": "areas.geojson", "text": AREAS, "name": "areas"})).unwrap();
        s.run("layer.addDataText", &json!({"fileName": "census.csv", "text": CENSUS, "name": "census"})).unwrap();
        s
    }

    fn joined_session() -> Session {
        let mut s = session();
        add(&mut s, "areas", "census").unwrap();
        s
    }

    fn add(s: &mut Session, layer: &str, from: &str) -> Result<Value, String> {
        s.run("layer.addJoin", &json!({"layer": layer, "field": "code", "joinTable": from}))
    }

    /// Field `name` of "areas", row by row; `None` when the layer has no such field.
    fn column(s: &Session, name: &str) -> Option<Vec<String>> {
        let ds = &s.map().layer_by_name("areas").unwrap().dataset;
        let i = ds.fields.iter().position(|f| f.name == name)?;
        Some((0..ds.features.len()).map(|r| ds.value(r, i).to_string().replace("<Null>", "")).collect())
    }

    fn people(s: &Session) -> Option<Vec<String>> {
        column(s, "census.people")
    }

    fn said(s: &Session, mark: u64) -> Vec<String> {
        s.notices_since(mark).iter().map(|n| n.text.to_string()).collect()
    }

    fn fields(s: &mut Session) -> Vec<(String, Value)> {
        let listed = s.run("layer.fields", &json!({"layer": "areas"})).unwrap();
        listed.as_array().unwrap().iter().map(|f| (f["name"].as_str().unwrap().to_string(), f["join"].clone())).collect()
    }

    #[test]
    fn a_join_adds_named_fields_and_says_what_matched() {
        let mut s = session();
        let mark = s.notice_mark();
        let out = add(&mut s, "areas", "census").unwrap();
        assert_eq!(out, json!({"name": "census", "fields": ["census.people"], "matched": 2, "unmatched": 1, "duplicateKeys": 1}));
        assert_eq!(people(&s).unwrap(), ["120", "45", ""]);
        assert_eq!(
            said(&s, mark),
            [
                "Joined 'census' to 'areas' on code = code: 2 of 3 rows matched; fields added: 1",
                "areas: join 'census': rows of 'census' repeating a key: 1; the first row of each key is joined",
                "areas: join 'census': 1 of 3 target records have no match: '3'",
                "areas: join 'census': 1 of 4 join-table rows matched no target: '9'",
            ]
        );
        assert_eq!(fields(&mut s), [("code".into(), Value::Null), ("kind".into(), Value::Null), ("census.people".into(), json!("census"))]);
        // Usable where a field is.
        let picked = s.run("select.byAttributes", &json!({"layer": "areas", "where": "\"census.people\" > 100"})).unwrap();
        assert_eq!(s.map().layer_by_name("areas").unwrap().selection, [0], "{picked}");
        let mark = s.notice_mark();
        s.run("layer.fields", &json!({"layer": "areas"})).unwrap();
        assert!(said(&s, mark).is_empty(), "nothing is said again while nothing changes");
    }

    #[test]
    fn joined_fields_are_read_only_but_readable() {
        let mut s = joined_session();
        let refused = "'census.people' comes from the join 'census' and is read-only: edit the joined table or layer, or remove the join";
        for (command, params) in [
            ("edit.setValue", json!({"field": "census.people", "row": 0, "value": 1})),
            ("edit.calculateField", json!({"field": "CENSUS.PEOPLE", "expression": "1"})),
            ("edit.calculateGeometry", json!({"field": "census.people", "property": "x"})),
            ("edit.deleteField", json!({"field": "census.people"})),
            ("edit.convertField", json!({"field": "census.people", "type": "Text"})),
            ("edit.fieldAlias", json!({"field": "census.people", "alias": "People"})),
            ("edit.addFeature", json!({"geometry": {"type": "Point", "coordinates": [0, 0]}, "attributes": {"census.people": 1}})),
        ] {
            let mut params = params;
            params["layer"] = json!("areas");
            assert_eq!(s.run(command, &params).unwrap_err(), refused, "{command}");
        }
        assert_eq!(people(&s).unwrap(), ["120", "45", ""]);
        s.run("edit.calculateField", &json!({"layer": "areas", "field": "kind", "expression": "\"census.people\""})).unwrap();
        assert_eq!(column(&s, "kind").unwrap(), ["120", "45", ""]);
    }

    #[test]
    fn the_join_follows_both_sides_and_undo() {
        let mut s = joined_session();
        // A change to the joined table.
        s.run("edit.setValue", &json!({"table": "census", "field": "people", "row": 0, "value": 500})).unwrap();
        assert_eq!(people(&s).unwrap(), ["500", "45", ""]);
        // A change to the layer's key, and a new row.
        s.run("edit.setValue", &json!({"layer": "areas", "field": "code", "row": 0, "value": 9})).unwrap();
        s.run(
            "edit.addFeature",
            &json!({"layer": "areas", "geometry": {"type": "Point", "coordinates": [0, 0]}, "attributes": {"code": 2}}),
        )
        .unwrap();
        assert_eq!(people(&s).unwrap(), ["7", "45", "", "45"]);
        for _ in 0..3 {
            s.run("edit.undo", &json!({})).unwrap();
        }
        assert_eq!(people(&s).unwrap(), ["120", "45", ""]);
        // The joined table removed: its fields go, said once, and the join waits for it.
        let mark = s.notice_mark();
        s.run("table.remove", &json!({"table": "census"})).unwrap();
        assert_eq!(people(&s), None);
        s.run("layer.fields", &json!({"layer": "areas"})).unwrap();
        assert_eq!(
            said(&s, mark),
            ["areas: the fields of join 'census' aren't there: no other table or layer of the map is named 'census'"]
        );
        s.run("edit.undo", &json!({})).unwrap();
        assert_eq!(people(&s).unwrap(), ["120", "45", ""]);
    }

    #[test]
    fn a_saved_project_keeps_the_join_and_not_its_columns() {
        let mut s = joined_session();
        let dir = Folder::new("save");
        let path = dir.file("joins.rgis");
        s.run("project.saveAs", &json!({"path": path})).unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved["requires"].as_array().unwrap().contains(&json!("layer-joins")));
        let layer = &saved["maps"][0]["layers"][0];
        assert_eq!(layer["joins"], json!([{"name": "census", "from": "census", "field": "code", "from_field": "code"}]));
        assert_eq!(layer["dataset"]["fields"].as_array().unwrap().len(), 2);
        assert_eq!(layer["dataset"]["features"][0]["attrs"].as_array().unwrap().len(), 2);
        assert_eq!(people(&s).unwrap(), ["120", "45", ""], "saving takes nothing from the open layer");

        let mut s = Session::new(Project::default());
        s.run("project.open", &json!({"path": path})).unwrap();
        assert_eq!(people(&s).unwrap(), ["120", "45", ""]);
        // An export keeps the joined values as fields of their own.
        let out = dir.file("out.geojson");
        s.run("share.exportLayer", &json!({"layer": "areas", "path": out})).unwrap();
        assert!(std::fs::read_to_string(&out).unwrap().contains("\"census.people\""));
    }

    #[test]
    fn publishing_to_the_source_file_leaves_joined_fields_out() {
        let dir = Folder::new("publish");
        let path = dir.file("areas.geojson");
        std::fs::write(&path, AREAS).unwrap();
        let mut s = Session::new(Project::default());
        s.run("layer.addData", &json!({"path": path})).unwrap();
        s.run("layer.addDataText", &json!({"fileName": "census.csv", "text": CENSUS, "name": "census"})).unwrap();
        add(&mut s, "areas", "census").unwrap();
        let state = |s: &mut Session| s.run("source.syncState", &json!({"layer": "areas"})).unwrap()["state"].clone();
        assert_eq!(state(&mut s), "inSync");
        s.run("edit.setValue", &json!({"layer": "areas", "field": "kind", "row": 0, "value": "z"})).unwrap();
        s.run("source.publish", &json!({"layer": "areas"})).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("\"z\"") && !written.contains("census"), "{written}");
        assert_eq!(people(&s).unwrap(), ["120", "45", ""]);
        assert_eq!(state(&mut s), "inSync");
    }

    #[test]
    fn removing_joins() {
        let mut s = joined_session();
        s.run("layer.addDataText", &json!({"fileName": "rates.csv", "text": "code,rate\n1,3\n", "name": "rates"})).unwrap();
        add(&mut s, "areas", "rates").unwrap();
        assert_eq!(add(&mut s, "areas", "Rates").unwrap_err(), "'areas' already has a join named 'rates'");
        let remove = |s: &mut Session, p: Value| s.run("layer.removeJoin", &p);
        assert_eq!(remove(&mut s, json!({"layer": "areas"})).unwrap_err(), "name is required: 'areas' has the joins 'census', 'rates'");
        assert_eq!(
            remove(&mut s, json!({"layer": "areas", "name": "x"})).unwrap_err(),
            "'areas' has no join named 'x'; it has 'census', 'rates'"
        );
        s.run("layer.definitionQuery", &json!({"layer": "areas", "where": "\"census.people\" > 0"})).unwrap();
        let mark = s.notice_mark();
        assert_eq!(remove(&mut s, json!({"layer": "areas", "name": "census"})).unwrap(), json!({"removed": 1}));
        assert_eq!(
            said(&s, mark)[..2],
            ["Removed join 'census' from 'areas'", "areas: its symbology, labels or definition query still name a removed joined field"]
        );
        assert_eq!(people(&s), None);
        assert_eq!(column(&s, "rates.rate").unwrap(), ["3", "", ""], "the other join stays");
        assert_eq!(s.run("layer.removeAllJoins", &json!({"layer": "areas"})).unwrap(), json!({"removed": 1}));
        assert_eq!(column(&s, "rates.rate"), None);
        assert_eq!(remove(&mut s, json!({"layer": "areas"})).unwrap_err(), "'areas' has no joins");
    }

    #[test]
    fn a_layer_joins_another_layers_own_fields() {
        let mut s = session();
        s.run("layer.addDataText", &json!({"fileName": "sites.geojson", "text": AREAS, "name": "sites"})).unwrap();
        add(&mut s, "sites", "census").unwrap();
        assert_eq!(add(&mut s, "areas", "sites").unwrap()["fields"], json!(["sites.kind"]));
        assert_eq!(add(&mut s, "sites", "areas").unwrap_err(), "'areas' joins 'sites' itself, directly or through other layers");
        s.run("layer.rename", &json!({"layer": "sites", "name": "places"})).unwrap();
        s.run("edit.setValue", &json!({"layer": "places", "field": "kind", "row": 0, "value": "new"})).unwrap();
        assert_eq!(column(&s, "sites.kind").unwrap(), ["new", "b", "c"], "a rename is followed, the field's name kept");
        assert_eq!(s.map().layer_by_name("areas").unwrap().joins[0].from, "places");
    }

    #[test]
    fn refusals() {
        let mut s = session();
        let run = |s: &mut Session, p: Value| s.run("layer.addJoin", &p).unwrap_err();
        assert_eq!(
            run(&mut s, json!({"layer": "areas", "field": "nope", "joinTable": "census"})),
            "[error.field-not-found] 'areas' has no field named 'nope'"
        );
        assert_eq!(
            run(&mut s, json!({"layer": "areas", "field": "code", "joinTable": "gone"})),
            "[error.layer-not-found] no other table or layer of the map is named 'gone'"
        );
        assert_eq!(
            run(&mut s, json!({"layer": "areas", "field": "code", "joinTable": "census", "joinField": 1})),
            "joinField must be a field's name"
        );
        let out = Folder::new("gpkg");
        let path = out.file("areas.gpkg");
        s.run("share.exportLayer", &json!({"layer": "areas", "path": path})).unwrap();
        s.run("gpkg.addLayer", &json!({"path": path, "name": "edited"})).unwrap();
        assert_eq!(
            run(&mut s, json!({"layer": "edited", "field": "code", "joinTable": "census"})),
            "'edited' is edited in a GeoPackage or PostGIS table, and joins aren't supported there yet"
        );
    }

    /// The fixture's join is worked out once the project is in a session.
    #[test]
    fn a_project_file_with_a_join_reads() {
        let project = crate::project::Project::from_json(include_str!("../../../../schema/fixtures/layer_joins.rgis")).unwrap();
        let mut s = Session::new(project);
        s.refresh_joins();
        let ds = &s.map().layers[0].dataset;
        assert_eq!(ds.fields.last().unwrap().name, "Census.people");
        assert_eq!(ds.value(1, 1).to_string(), "45");
    }
}

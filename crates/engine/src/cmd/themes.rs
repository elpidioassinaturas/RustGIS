//! Map themes (#4887): record which of a map's layers, web tile layers and groups are visible,
//! and switch the map between such records.

use rustgis_map::Map;
use rustgis_map::themes::{MAX_THEME_NAME, MAX_THEMES, MapTheme};
use serde_json::{Value, json};

use super::navigate::map_at;
use super::ps;
use crate::{CmdResult, CommandSpec as C, OnACopy, Session};

pub fn commands() -> Vec<C> {
    vec![
        C::new("map.theme.add", "New Map Theme", "Layers", add).inputs(map_inputs).roles(&[]).effects(crate::policy::Effects::NONE)
            .on_a_copy(OnACopy::UnlessItTouchesFiles)
            .params(r#"{"name": string (at most 120 characters; a number is added when another theme of the map has it), "map"?: name (default: the active map)} — records which of the map's layers, web tile layers and groups are visible now"#),
        C::new("map.theme.apply", "Apply Map Theme", "Layers", apply).inputs(theme_inputs).roles(&[]).effects(crate::policy::Effects::NONE)
            .on_a_copy(OnACopy::UnlessItTouchesFiles)
            .params(r#"{"name": string, "map"?: name (default: the active map)} — shows and hides layers, web tile layers and groups as the theme records them, one undo step; what it doesn't record keeps its visibility"#),
        C::new("map.theme.update", "Update Map Theme", "Layers", update).inputs(theme_inputs).roles(&[]).effects(crate::policy::Effects::NONE)
            .on_a_copy(OnACopy::UnlessItTouchesFiles)
            .params(r#"{"name": string, "map"?: name (default: the active map)} — records the map's visibility now in place of the theme's"#),
        C::new("map.theme.rename", "Rename Map Theme", "Layers", rename).inputs(theme_inputs).roles(&[]).effects(crate::policy::Effects::NONE)
            .on_a_copy(OnACopy::UnlessItTouchesFiles)
            .params(r#"{"name": string, "newName": string (at most 120 characters; a number is added when another theme of the map has it), "map"?: name}"#),
        C::new("map.theme.remove", "Remove Map Theme", "Layers", remove).inputs(theme_inputs).roles(&[]).effects(crate::policy::Effects::NONE)
            .on_a_copy(OnACopy::UnlessItTouchesFiles)
            .params(r#"{"name": string, "map"?: name}"#),
        C::new("map.themes", "Map Themes", "Layers", list).inputs(map_inputs).roles(&[]).effects(crate::policy::Effects::NONE)
            .view()
            .params(r#"{"map"?: name (default: the active map)} → [{name, visible: [names it shows], hidden: [names it hides], uncovered: how many of the map's it doesn't record, missing: how many it records that the map no longer has}], counting layers, web tile layers and groups"#),
    ]
}

/// The name given under `key`, trimmed and within the limit.
fn given_name(p: &Value, key: &str) -> Result<String, String> {
    let name = ps(p, key).map(str::trim).filter(|n| !n.is_empty()).ok_or_else(|| format!("{key} is required"))?;
    super::within(key, "a map theme's name", name, MAX_THEME_NAME)
}

/// The map and theme `p` names; the theme by its name, ignoring case.
fn theme_at(input: &impl super::InputSource, p: &Value) -> Result<(usize, usize), String> {
    let mi = map_at(input, p)?;
    let name = ps(p, "name").map(str::trim).filter(|n| !n.is_empty()).ok_or("name is required")?;
    let context = input.input_context();
    let ti = context.project.maps.get(mi).and_then(|m| m.theme_index(name));
    Ok((mi, ti.ok_or_else(|| format!("no map theme '{name}'"))?))
}

/// Binds the map and the layers a theme records or shows.
fn map_inputs(input: &super::InputContext<'_>, p: &Value) -> Result<super::Inputs, String> {
    let map = input.project.maps.get(map_at(input, p)?).ok_or("no map")?;
    let mut inputs = super::Inputs::layers(map.layers.iter().map(|l| (map, l)));
    inputs.maps.push(map.instance_id());
    Ok(inputs)
}

/// As [`map_inputs`], and the theme named.
fn theme_inputs(input: &super::InputContext<'_>, p: &Value) -> Result<super::Inputs, String> {
    let (mi, ti) = theme_at(input, p)?;
    let mut inputs = map_inputs(input, p)?;
    let name = input.project.maps.get(mi).and_then(|m| m.themes.get(ti)).map(|t| &t.name);
    inputs.state = json!({"theme": ti, "name": name});
    Ok(inputs)
}

/// `base`, numbered when another of the map's themes (not `own`) has it, ignoring case.
fn unique_name(map: &Map, own: Option<usize>, base: &str) -> String {
    let taken = |n: &str| map.theme_index(n).is_some_and(|i| Some(i) != own);
    super::numbered_within(base, MAX_THEME_NAME, taken)
}

fn add(s: &mut Session, p: &Value) -> CmdResult {
    let mi = map_at(s, p)?;
    let given = given_name(p, "name")?;
    let map = s.project.maps.get_mut(mi).ok_or("no map")?;
    if map.themes.len() >= MAX_THEMES {
        return Err(format!("a map keeps at most {MAX_THEMES} themes"));
    }
    let name = unique_name(map, None, &given);
    let theme = map.record_theme(name.clone())?;
    let ti = map.themes.len();
    map.themes.push(theme);
    super::say_name_cut(s, "New Map Theme", "the name given", &given, &name);
    say_shared_tile_names(s, mi, ti);
    Ok(json!({"name": name}))
}

/// Web tile layers have no saved id, so a theme records them by name: say when a name theme `ti`
/// records is shared, by the map's tile layers or (one removed since) by its own records.
fn say_shared_tile_names(s: &mut Session, mi: usize, ti: usize) {
    let shared = s.project.maps.get(mi).is_some_and(|m| {
        let mut here = std::collections::HashMap::new();
        for t in &m.tiles {
            *here.entry(t.name.as_str()).or_insert(0) += 1;
        }
        let mut recorded = std::collections::HashSet::new();
        m.themes.get(ti).is_some_and(|theme| {
            theme.tiles.iter().any(|t| {
                let again = !recorded.insert(t.name.as_str());
                here.get(t.name.as_str()).is_some_and(|n| again || *n > 1)
            })
        })
    });
    if shared {
        let text = "Web tile layers that share a name are told apart only by their order: give them different names for a map theme to keep to each";
        s.notify(text, false);
    }
}

fn apply(s: &mut Session, p: &Value) -> CmdResult {
    let (mi, ti) = theme_at(s, p)?;
    let map = s.project.maps.get_mut(mi).ok_or("no map")?;
    let name = map.themes.get(ti).map(|t| t.name.clone()).ok_or("no map theme")?;
    let done = map.apply_theme(ti).ok_or("no map theme")?;
    // Nothing shown or hidden is no edit: no undo step.
    if done.changed == 0 {
        s.request_only = true;
    }
    let (uncovered, missing) = (done.uncovered, done.missing);
    let left = format!("Theme '{name}' doesn't cover {uncovered} layer(s) or group(s) of this map: their visibility is left as it was");
    let gone = format!("{missing} layer(s) or group(s) that are no longer in this map");
    match (uncovered, missing) {
        (0, 0) => {}
        (_, 0) => s.notify(left, false),
        (0, _) => s.notify(format!("Theme '{name}' records {gone}"), false),
        _ => s.notify(format!("{left}. It also records {gone}"), false),
    }
    say_shared_tile_names(s, mi, ti);
    Ok(json!({"name": name, "changed": done.changed, "uncovered": uncovered, "missing": missing}))
}

fn update(s: &mut Session, p: &Value) -> CmdResult {
    let (mi, ti) = theme_at(s, p)?;
    let map = s.project.maps.get_mut(mi).ok_or("no map")?;
    let name = map.themes.get(ti).map(|t| t.name.clone()).ok_or("no map theme")?;
    let now = map.record_theme(name.clone())?;
    let theme: &mut MapTheme = map.themes.get_mut(ti).ok_or("no map theme")?;
    if *theme == now {
        s.request_only = true;
    } else {
        *theme = now;
    }
    say_shared_tile_names(s, mi, ti);
    Ok(json!({"name": name}))
}

fn rename(s: &mut Session, p: &Value) -> CmdResult {
    let new = given_name(p, "newName")?;
    let (mi, ti) = theme_at(s, p)?;
    let map = s.project.maps.get_mut(mi).ok_or("no map")?;
    let name = unique_name(map, Some(ti), &new);
    let theme = map.themes.get_mut(ti).ok_or("no map theme")?;
    if theme.name == name {
        s.request_only = true;
    } else {
        theme.name.clone_from(&name);
    }
    super::say_name_cut(s, "Rename Map Theme", "the name given", &new, &name);
    Ok(json!({"name": name}))
}

fn remove(s: &mut Session, p: &Value) -> CmdResult {
    let (mi, ti) = theme_at(s, p)?;
    let map = s.project.maps.get_mut(mi).ok_or("no map")?;
    map.themes.remove(ti);
    Ok(Value::Null)
}

fn list(s: &mut Session, p: &Value) -> CmdResult {
    let map = s.project.maps.get(map_at(s, p)?).ok_or("no map")?;
    let names: Vec<&str> = (map.layers.iter().map(|l| l.name.as_str()))
        .chain(map.groups.iter().map(|g| g.name.as_str()))
        .chain(map.tiles.iter().map(|t| t.name.as_str()))
        .collect();
    let themes = map.themes.iter().enumerate().map(|(i, theme)| {
        let state = map.theme_state(i).unwrap_or_default();
        let recorded: Vec<Option<bool>> = state.layers.into_iter().chain(state.groups).chain(state.tiles).collect();
        let those = |visible| -> Vec<&str> { names.iter().zip(&recorded).filter(|(_, v)| **v == Some(visible)).map(|(n, _)| *n).collect() };
        let uncovered = recorded.iter().filter(|v| v.is_none()).count();
        json!({"name": theme.name, "visible": those(true), "hidden": those(false), "uncovered": uncovered, "missing": state.missing})
    });
    Ok(Value::Array(themes.collect()))
}

//! Map themes (#4887): named records of which of a map's layers, web tile layers and groups are
//! visible, to switch a map between them.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::Map;
use crate::layout::numbered_within;

/// Most themes a map keeps (files are hostile).
pub const MAX_THEMES: usize = 200;

/// Most layers, groups or web tile layers one theme records, each.
pub const MAX_THEME_ENTRIES: usize = 10_000;

/// The longest theme name.
pub const MAX_THEME_NAME: usize = 120;

/// The longest tile layer name, as `TileLayer::repair` keeps it.
const MAX_TILE_NAME: usize = 120;

/// Which layers of its map were visible when the theme was recorded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapTheme {
    pub name: String,
    /// The map's layers, by id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layers: Vec<ThemeItem>,
    /// Its layer groups, by id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<ThemeItem>,
    /// Its web tile layers, which have no saved id: by name, same-named ones in their order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiles: Vec<ThemeTile>,
}

/// A layer or group a theme records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemeItem {
    pub id: u32,
    pub visible: bool,
}

/// A web tile layer a theme records.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemeTile {
    pub name: String,
    pub visible: bool,
}

/// What applying a theme to its map does, counting layers, web tile layers and groups.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThemeApplied {
    /// Shown or hidden by it.
    pub changed: usize,
    /// In the map but not in the theme: left as they are.
    pub uncovered: usize,
    /// In the theme but no longer in the map.
    pub missing: usize,
}

/// What a theme records of its map, one entry for each layer, group and web tile layer the map
/// has, in the map's order: None for one the theme doesn't record.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThemeState {
    pub layers: Vec<Option<bool>>,
    pub groups: Vec<Option<bool>>,
    pub tiles: Vec<Option<bool>>,
    /// Recorded but no longer in the map.
    pub missing: usize,
}

/// What [`Map::repair_themes`] changed in a file's themes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThemeRepairs {
    pub themes_removed: usize,
    pub entries_removed: usize,
    /// Names cut, filled in or numbered.
    pub renamed: usize,
}

impl Map {
    /// The theme named `name`, ignoring case.
    pub fn theme_index(&self, name: &str) -> Option<usize> {
        let name = name.to_lowercase();
        self.themes.iter().position(|t| t.name.to_lowercase() == name)
    }

    /// The visibility of the map's layers, web tile layers and groups now, as a theme. Refused
    /// past [`MAX_THEME_ENTRIES`], never recorded in part.
    pub fn record_theme(&self, name: String) -> Result<MapTheme, String> {
        if self.layers.len() > MAX_THEME_ENTRIES || self.tiles.len() > MAX_THEME_ENTRIES {
            return Err(format!("a map theme records at most {MAX_THEME_ENTRIES} layers"));
        }
        Ok(MapTheme {
            name,
            layers: self.layers.iter().map(|l| ThemeItem { id: l.id, visible: l.visible }).collect(),
            groups: self.groups.iter().map(|g| ThemeItem { id: g.id, visible: g.visible }).collect(),
            tiles: self.tiles.iter().map(|t| ThemeTile { name: t.name.clone(), visible: t.visible }).collect(),
        })
    }

    /// For each of the map's tile layers, the entry of `theme.tiles` that records it: the nth tile
    /// layer of a name takes the nth entry of that name. `renamed` reads one layer by the name it
    /// had.
    fn theme_tile_entries(&self, theme: &MapTheme, renamed: Option<(usize, &str)>) -> Vec<Option<usize>> {
        let mut by_name: HashMap<&str, std::collections::VecDeque<usize>> = HashMap::new();
        for (i, t) in theme.tiles.iter().enumerate() {
            by_name.entry(t.name.as_str()).or_default().push_back(i);
        }
        self.tiles
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let name = renamed.filter(|(j, _)| *j == i).map_or(t.name.as_str(), |(_, old)| old);
                by_name.get_mut(name).and_then(std::collections::VecDeque::pop_front)
            })
            .collect()
    }

    /// What theme `index` records of the map's layers, groups and web tile layers. None when
    /// there is no such theme.
    pub fn theme_state(&self, index: usize) -> Option<ThemeState> {
        let theme = self.themes.get(index)?;
        let mut layers = HashMap::new();
        for e in &theme.layers {
            layers.entry(e.id).or_insert(e.visible);
        }
        let mut groups = HashMap::new();
        for e in &theme.groups {
            groups.entry(e.id).or_insert(e.visible);
        }
        let recorded = layers.len() + groups.len() + theme.tiles.len();
        let layers: Vec<_> = self.layers.iter().map(|l| layers.get(&l.id).copied()).collect();
        let groups: Vec<_> = self.groups.iter().map(|g| groups.get(&g.id).copied()).collect();
        let tiles: Vec<_> =
            self.theme_tile_entries(theme, None).into_iter().map(|at| at.and_then(|at| theme.tiles.get(at)).map(|t| t.visible)).collect();
        let found = layers.iter().chain(&groups).chain(&tiles).filter(|v| v.is_some()).count();
        Some(ThemeState { layers, groups, tiles, missing: recorded.saturating_sub(found) })
    }

    /// Shows and hides what theme `index` records; what it doesn't record stays as it is. None
    /// when there is no such theme.
    pub fn apply_theme(&mut self, index: usize) -> Option<ThemeApplied> {
        let state = self.theme_state(index)?;
        let mut done = ThemeApplied { missing: state.missing, ..ThemeApplied::default() };
        let mut set = |visible: &mut bool, want: Option<bool>| match want {
            Some(want) => {
                done.changed += usize::from(*visible != want);
                *visible = want;
            }
            None => done.uncovered += 1,
        };
        self.layers.iter_mut().zip(state.layers).for_each(|(l, want)| set(&mut l.visible, want));
        self.groups.iter_mut().zip(state.groups).for_each(|(g, want)| set(&mut g.visible, want));
        self.tiles.iter_mut().zip(state.tiles).for_each(|(t, want)| set(&mut t.visible, want));
        Some(done)
    }

    /// Keeps each theme's record of tile layer `index`, just renamed from `old`.
    pub fn follow_tile_rename(&mut self, index: usize, old: &str) {
        let Some(new) = self.tiles.get(index).map(|t| t.name.clone()) else { return };
        let entries: Vec<Vec<Option<usize>>> = self.themes.iter().map(|th| self.theme_tile_entries(th, Some((index, old)))).collect();
        for (theme, entries) in self.themes.iter_mut().zip(entries) {
            let mut rest: Vec<Option<ThemeTile>> = std::mem::take(&mut theme.tiles).into_iter().map(Some).collect();
            // In the map's order, so same-named layers keep their own entries; then the rest.
            let mut ordered = Vec::with_capacity(rest.len());
            for (i, at) in entries.into_iter().enumerate() {
                if let Some(mut t) = at.and_then(|at| rest.get_mut(at)).and_then(Option::take) {
                    if i == index {
                        t.name.clone_from(&new);
                    }
                    ordered.push(t);
                }
            }
            ordered.extend(rest.into_iter().flatten());
            theme.tiles = ordered;
        }
    }

    /// Bounds a file's themes and gives each a name of its own.
    pub fn repair_themes(&mut self) -> ThemeRepairs {
        let mut done = ThemeRepairs { themes_removed: self.themes.len().saturating_sub(MAX_THEMES), ..ThemeRepairs::default() };
        self.themes.truncate(MAX_THEMES);
        let mut taken: HashSet<String> = HashSet::new();
        for theme in &mut self.themes {
            for items in [&mut theme.layers, &mut theme.groups] {
                done.entries_removed += items.len().saturating_sub(MAX_THEME_ENTRIES);
                items.truncate(MAX_THEME_ENTRIES);
            }
            done.entries_removed += theme.tiles.len().saturating_sub(MAX_THEME_ENTRIES);
            theme.tiles.truncate(MAX_THEME_ENTRIES);
            // Cut as the tile layer's own name is, so the two still match.
            for t in &mut theme.tiles {
                if t.name.chars().nth(MAX_TILE_NAME).is_some() {
                    t.name = t.name.chars().take(MAX_TILE_NAME).collect();
                }
            }
            let cut: String = theme.name.trim().chars().take(MAX_THEME_NAME).collect();
            let base = if cut.is_empty() { "Theme".to_string() } else { cut };
            let name = numbered_within(&base, MAX_THEME_NAME, |n| taken.contains(&n.to_lowercase()));
            taken.insert(name.to_lowercase());
            done.renamed += usize::from(name != theme.name);
            theme.name = name;
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LayerGroup, TileKind, TileLayer};
    use rustgis_data::{Dataset, GeometryType};

    fn layer(m: &mut Map, name: &str) -> u32 {
        m.add_dataset(Dataset::new(name, GeometryType::Point, vec![]))
    }

    fn tile(m: &mut Map, name: &str, visible: bool) {
        let mut t = TileLayer::new(name, TileKind::Raster, "https://example.com/{z}/{x}/{y}.png");
        t.visible = visible;
        m.tiles.push(t);
    }

    fn shown(m: &Map) -> Vec<bool> {
        m.tiles.iter().map(|t| t.visible).collect()
    }

    #[test]
    fn same_named_tile_layers_keep_their_own_entries_through_a_rename() {
        let mut m = Map::new("Map");
        tile(&mut m, "Imagery", true);
        tile(&mut m, "Imagery", false);
        let theme = m.record_theme("First".into()).unwrap();
        m.themes.push(theme);
        m.tiles[0].name = "Satellite".into();
        m.follow_tile_rename(0, "Imagery");
        m.tiles.iter_mut().for_each(|t| t.visible = !t.visible);
        let done = m.apply_theme(0).unwrap();
        assert_eq!((done, shown(&m)), (ThemeApplied { changed: 2, uncovered: 0, missing: 0 }, vec![true, false]));
    }

    #[test]
    fn a_map_past_what_a_theme_records_is_refused_not_recorded_in_part() {
        let mut m = Map::new("Map");
        layer(&mut m, "a");
        let one = m.layers[0].clone();
        m.layers = vec![one; MAX_THEME_ENTRIES + 1];
        assert_eq!(m.record_theme("t".into()).unwrap_err(), "a map theme records at most 10000 layers");
        m.layers.pop();
        assert_eq!(m.record_theme("t".into()).unwrap().layers.len(), MAX_THEME_ENTRIES);
    }

    #[test]
    fn a_removed_layer_s_id_is_not_given_to_a_new_one() {
        let mut m = Map::new("Map");
        let a = layer(&mut m, "a");
        let group = m.add_group(LayerGroup::new("g"));
        let theme = m.record_theme("t".into()).unwrap();
        m.themes.push(theme);
        m.remove_layers(&[a]);
        m.remove_groups(&[group]);
        // As a file without `next_layer_id` reads.
        m.next_layer_id = 0;
        let new = layer(&mut m, "b");
        assert!(new != a && new != group, "{new}");
        let done = m.apply_theme(0).unwrap();
        assert_eq!(done, ThemeApplied { changed: 0, uncovered: 1, missing: 2 });
    }
}

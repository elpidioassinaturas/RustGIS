//! The Themes menu (Home › Navigate › Themes, #4887): the active map's themes, each shown, updated,
//! renamed or removed from its row, all through the `map.theme.*` commands, so all of it undoes.

use egui::{Ui, vec2};
use serde_json::json;

use crate::{RustGisApp, dialogs, i18n, widgets};

/// Most of a map theme's name its row in the Themes menu shows; the rest is in the row's tip.
const THEME_NAME_SHOWN: usize = 40;

/// The active map's themes (#4887): a row each, which shows what the theme records, with the
/// buttons that update, rename and remove it. A dot marks those the map shows now.
pub(crate) fn menu(ui: &mut Ui, app: &mut RustGisApp) {
    let map = app.session.map();
    let themes: Vec<(String, bool)> = map.themes.iter().map(|t| t.name.clone()).zip(map.themes_shown()).collect();
    if themes.is_empty() {
        ui.label(egui::RichText::new(tl!("No themes yet")).weak());
    }
    for (name, shown) in themes {
        let cut = name.chars().nth(THEME_NAME_SHOWN).is_some();
        let label = if cut { format!("{}…", name.chars().take(THEME_NAME_SHOWN).collect::<String>().trim_end()) } else { name.clone() };
        let act = |ui: &mut Ui, icon: &str, tip: &str| {
            let r = widgets::icon_button(ui, icon, tip);
            r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tip));
            r.clicked()
        };
        let (apply, command) = egui::Sides::new().show(
            ui,
            |ui| {
                let row = ui.add(widgets::choice_button(ui, shown, i18n::shaped(&label)).min_size(vec2(0.0, 26.0)));
                widgets::choice_info(ui, &row, shown, &name);
                let row = if cut { row.on_hover_text(i18n::shaped(&name)) } else { row };
                row.clicked()
            },
            |ui| {
                // From the right.
                let named = [("name", name.as_str())];
                let remove = act(ui, "delete", &i18n::fmt("Remove {name}", &named));
                let rename = act(ui, "edit", &i18n::fmt("Rename {name}…", &named));
                let update = act(ui, "reload", &i18n::fmt("Update {name} to what the map shows now", &named));
                match (update, rename, remove) {
                    (true, ..) => Some("map.theme.update"),
                    (_, true, _) => Some("map.theme.rename"),
                    (.., true) => Some("map.theme.remove"),
                    _ => None,
                }
            },
        );
        // An error is said by `run`.
        match if apply { Some("map.theme.apply") } else { command } {
            Some("map.theme.rename") => drop(dialogs::rename_theme(app, &name)),
            Some(id) => drop(app.run_by_user(id, json!({ "name": name }))),
            None => continue,
        }
        ui.close();
    }
    ui.separator();
    widgets::menu_item(ui, app, "map_theme_new", "New Map Theme…", "ui.dialog", json!({"name": "theme"}));
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::accesskit::{Role, Toggled};
    use egui_kittest::{
        Harness,
        kittest::{NodeT, Queryable},
    };

    /// The whole window over `app`.
    fn window(mut app: RustGisApp) -> Harness<'static, RustGisApp> {
        app.ui.right_open.clear();
        app.ui.right = None;
        let mut h = Harness::builder().with_size(vec2(1366.0, 700.0)).with_max_steps(64).build_ui_state(
            |ui, app: &mut RustGisApp| {
                app.logic(ui.ctx());
                app.ui(ui);
            },
            app,
        );
        h.run_steps(6);
        h
    }

    /// Clicks the button called `label`.
    fn press(h: &mut Harness<'static, RustGisApp>, label: &str) {
        h.get_by_role_and_label(Role::Button, label).click();
        h.run_steps(6);
    }

    fn names(h: &Harness<'static, RustGisApp>) -> Vec<String> {
        h.state().session.map().themes.iter().map(|t| t.name.clone()).collect()
    }

    /// Whether the row of theme `name` in the open menu says the map shows it.
    fn marked(h: &Harness<'static, RustGisApp>, name: &str) -> bool {
        h.get_by_role_and_label(Role::RadioButton, name).accesskit_node().toggled() == Some(Toggled::True)
    }

    fn cities(h: &Harness<'static, RustGisApp>) -> bool {
        h.state().session.map().layer_by_name("Cities").unwrap().visible
    }

    #[test]
    fn a_theme_is_made_shown_updated_renamed_and_removed_from_the_menu() {
        let mut h = window(RustGisApp::with_sample());
        assert!(cities(&h));
        // Small, under Bookmarks: two large buttons would take too much of the Home tab.
        let [bookmarks, themes] = ["Bookmarks", "Themes"].map(|label| h.get_by_role_and_label(Role::Button, label).rect());
        assert!(bookmarks.max.y <= themes.min.y && bookmarks.min.x == themes.min.x, "{bookmarks:?} {themes:?}");
        press(&mut h, "Themes");
        assert!(h.query_by_label("No themes yet").is_some());
        press(&mut h, "New Map Theme…");
        h.event(egui::Event::Text("With cities".into()));
        h.run_steps(2);
        h.key_press(egui::Key::Enter);
        h.run_steps(4);
        assert_eq!((names(&h), h.state().dialogs.open), (vec!["With cities".to_string()], None));

        // The dot goes with what the map shows, and a click on the row brings it back.
        press(&mut h, "Themes");
        assert!(marked(&h, "With cities"));
        press(&mut h, "Themes");
        h.state_mut().run("layer.visibility", json!({"layer": "Cities", "visible": false})).unwrap();
        press(&mut h, "Themes");
        assert!(!marked(&h, "With cities"));
        h.get_by_role_and_label(Role::RadioButton, "With cities").click();
        h.run_steps(6);
        assert!(cities(&h), "the theme is shown");
        assert!(h.query_by_role_and_label(Role::RadioButton, "With cities").is_none(), "a pick closes the menu");
        h.state_mut().run("edit.undo", json!({})).unwrap();
        assert!(!cities(&h), "one undo step");

        press(&mut h, "Themes");
        press(&mut h, "Update With cities to what the map shows now");
        press(&mut h, "Themes");
        assert!(marked(&h, "With cities") && !cities(&h), "it records the map without the cities");

        press(&mut h, "Rename With cities…");
        h.event(egui::Event::Text("Bare".into()));
        h.run_steps(2);
        press(&mut h, "Rename");
        assert_eq!((names(&h), h.state().dialogs.open), (vec!["Bare".to_string()], None));

        press(&mut h, "Themes");
        press(&mut h, "Remove Bare");
        assert!(names(&h).is_empty());
        h.state_mut().run("edit.undo", json!({})).unwrap();
        assert_eq!(names(&h), ["Bare"]);
    }

    /// As many themes as a map takes, with the longest names: the menu stays in the window, scrolls
    /// to New Map Theme, and a row still acts on its own theme.
    #[test]
    fn a_long_list_of_long_names_stays_in_the_window() {
        let mut app = RustGisApp::with_sample();
        let long = |i: usize| format!("{i:03} {}", "W".repeat(116));
        for i in 0..rustgis_engine::map::themes::MAX_THEMES {
            app.session.run("map.theme.add", &json!({"name": long(i)})).unwrap();
        }
        let mut h = window(app);
        press(&mut h, "Themes");
        let row = h.get_by_role_and_label(Role::RadioButton, &long(0)).rect();
        let remove = h.get_by_role_and_label(Role::Button, &format!("Remove {}", long(0))).rect();
        let screen = h.ctx.content_rect();
        assert!(screen.contains_rect(row) && screen.contains_rect(remove) && row.max.x < remove.min.x, "{row:?} {remove:?}");
        assert!(
            !screen.contains_rect(h.get_by_role_and_label(Role::Button, "New Map Theme…").rect()),
            "the list is longer than the window"
        );
        h.hover_at(row.center());
        for _ in 0..3 {
            h.event(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                source: egui::MouseWheelSource::Wheel,
                delta: vec2(0.0, -10_000.0),
                phase: egui::TouchPhase::Move,
                modifiers: egui::Modifiers::NONE,
            });
            h.run_steps(20);
        }
        assert!(screen.contains_rect(h.get_by_role_and_label(Role::Button, "New Map Theme…").rect()), "the menu scrolls to its end");
        press(&mut h, &format!("Remove {}", long(199)));
        assert_eq!(names(&h).last().cloned(), Some(long(198)));
    }
}

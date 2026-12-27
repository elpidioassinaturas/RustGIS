//! Named checkpoints: taking, listing and restoring them (#4884).

use super::*;
use rustgis_data::loss::LossCode;

fn run(s: &mut Session, id: &str, params: Value) -> Value {
    s.run(id, &params).unwrap()
}

fn take(s: &mut Session, name: &str) {
    run(s, "project.checkpoint", json!({"name": name}));
}

fn restore(s: &mut Session, name: &str) -> Value {
    run(s, "project.restore", json!({"name": name}))
}

fn names(s: &mut Session) -> Vec<String> {
    let list = run(s, "project.checkpoints", json!({}));
    list.as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap().to_string()).collect()
}

fn layers(s: &Session) -> Vec<String> {
    s.map().layers.iter().map(|l| l.name.clone()).collect()
}

fn rows(s: &Session, layer: &str) -> usize {
    s.map().layer_by_name(layer).unwrap().dataset.features.len()
}

fn add_city(s: &mut Session) {
    run(s, "edit.addFeature", json!({"layer": "Cities", "geometry": {"type": "Point", "coordinates": [1.0, 2.0]}}));
}

#[test]
fn restore_brings_the_project_back_as_one_undo_step() {
    let mut s = world();
    let (before, cities) = (layers(&s), rows(&s, "Cities"));
    s.path = Some("kept.rgis".into());
    s.mark_saved();
    take(&mut s, "start");
    run(&mut s, "layer.rename", json!({"layer": "Rivers", "name": "Streams"}));
    run(&mut s, "layer.remove", json!({"layer": "Lakes"}));
    add_city(&mut s);
    let changed = layers(&s);
    let depth = s.undo_depth();
    let mark = s.notice_mark();
    assert_eq!(restore(&mut s, "start"), json!({"name": "start", "savedSince": []}));
    assert_eq!((layers(&s), rows(&s, "Cities")), (before, cities));
    assert_eq!(s.undo_depth(), depth + 1);
    assert_eq!(s.path.as_deref(), Some(std::path::Path::new("kept.rgis")));
    assert!(s.dirty());
    let said: Vec<_> = s.notices_since(mark).iter().map(|n| n.text.clone()).collect();
    let restored = "Restored checkpoint \"start\"; Undo returns to how the project was. The project wasn't saved, \
                    and files written since the checkpoint stay as they are.";
    assert_eq!(said, [restored]);
    run(&mut s, "edit.undo", json!({}));
    assert_eq!((layers(&s), rows(&s, "Cities")), (changed, cities + 1));
    // The checkpoint stays, to go back to again.
    restore(&mut s, "start");
    assert_eq!(rows(&s, "Cities"), cities);
}

#[test]
fn a_checkpoint_reaches_past_the_undo_limit() {
    let mut s = world();
    let name = s.project.name.clone();
    take(&mut s, "start");
    for i in 0..250 {
        run(&mut s, "project.rename", json!({"name": format!("try {i}")}));
    }
    assert!(s.undo_depth() < 250);
    restore(&mut s, "start");
    assert_eq!(s.project.name, name);
}

#[test]
fn a_script_takes_and_restores_a_checkpoint_in_one_step() {
    let mut s = world();
    let cities = rows(&s, "Cities");
    let depth = s.undo_depth();
    let script = "project.checkpoint {\"name\": \"a\"}\nlayer.remove {\"layer\": \"Cities\"}\nproject.restore {\"name\": \"a\"}";
    run(&mut s, "script.run", json!({"script": script}));
    assert_eq!(rows(&s, "Cities"), cities);
    assert!(s.undo_depth() <= depth + 1);
}

#[test]
fn a_failed_restore_changes_nothing() {
    let mut s = world();
    let depth = s.undo_depth();
    let err = s.run("project.restore", &json!({"name": "none"})).unwrap_err();
    assert!(err.contains("no checkpoint named \"none\""), "{err}");
    for bad in [json!({}), json!({"name": "  "}), json!({"name": "x".repeat(201)})] {
        assert!(s.run("project.checkpoint", &bad).is_err(), "{bad}");
    }
    assert_eq!(s.undo_depth(), depth);
    assert!(names(&mut s).is_empty());
}

#[test]
fn the_oldest_checkpoints_go_past_ten_and_are_named() {
    let mut s = world();
    for i in 0..10 {
        take(&mut s, &format!("c{i}"));
    }
    // A name used again is replaced, not a new one.
    let mark = s.notice_mark();
    assert_eq!(run(&mut s, "project.checkpoint", json!({"name": "c3"})), json!({"name": "c3", "replaced": true, "count": 10}));
    assert!(s.notices_since(mark).iter().all(|n| n.loss().is_none()));
    let mark = s.notice_mark();
    take(&mut s, "last");
    let dropped = s.notices_since(mark).iter().find(|n| n.loss() == Some(LossCode::DroppedCheckpoints)).unwrap();
    assert_eq!(dropped.text, "Dropped the checkpoints c0: a project keeps up to 10, within its memory budget.");
    assert_eq!(names(&mut s), ["c1", "c2", "c4", "c5", "c6", "c7", "c8", "c9", "c3", "last"]);
}

#[test]
fn checkpoints_stay_within_the_memory_budget() {
    let mut s = world();
    take(&mut s, "small");
    s.undo_memory.limit = 1;
    let mark = s.notice_mark();
    take(&mut s, "newest");
    assert_eq!(names(&mut s), ["newest"]);
    assert!(s.notices_since(mark).iter().any(|n| n.loss() == Some(LossCode::DroppedCheckpoints)));
}

#[test]
fn checkpoints_count_what_the_project_no_longer_shares_and_go_with_it() {
    let mut s = world();
    take(&mut s, "a");
    let size = |s: &mut Session| run(s, "project.checkpoints", json!({}))[0]["bytes"].as_u64().unwrap();
    let shared = size(&mut s);
    add_city(&mut s);
    assert!(size(&mut s) > shared, "the rows as they were are now the checkpoint's own");
    run(&mut s, "project.new", json!({}));
    assert!(names(&mut s).is_empty());
}

#[test]
fn an_agent_does_not_restore_over_the_users_changes() {
    let mut s = world();
    s.actor = Some("agent".into());
    take(&mut s, "a");
    add_city(&mut s);
    restore(&mut s, "a");
    s.actor = None;
    add_city(&mut s);
    s.actor = Some("agent".into());
    let err = s.run("project.restore", &json!({"name": "a"})).unwrap_err();
    assert_eq!(err, "an agent cannot restore \"a\": the user changed the project since it was taken");
    s.actor = None;
    restore(&mut s, "a");
}

#[test]
fn an_edit_short_of_memory_drops_checkpoints_before_it_is_refused() {
    let mut s = world();
    let without = s.undo_memory.held(&s.project, &[], &[]);
    take(&mut s, "a");
    take(&mut s, "b");
    let with = s.undo_memory.held(&s.project, &[], &[]);
    assert!(with > without);
    // The least memory whose share for RustGIS holds the project and a one byte copy.
    let (mut low, mut high) = (0u64, 1u64 << 40);
    while low < high {
        let middle = (low + high) / 2;
        if rustgis_data::memory::usable(Some(middle)).is_some_and(|usable| usable > without) {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    s.undo_memory.memory = Some(low);
    let (mut undo, mut redo) = (Vec::new(), Vec::new());
    assert!(s.undo_memory.can_fit(&s.project, &undo, &redo, 1, s.state).is_ok());
    assert!(s.undo_memory.make_room(&s.project, &mut undo, &mut redo, 1, |_, _| Ok(None), s.state).is_ok());
    assert_eq!(s.undo_memory.dropped_checkpoints, ["a", "b"]);
    assert!(s.undo_memory.checkpoints.is_empty());
}

#[test]
fn the_session_log_has_the_checkpoint_a_restore_names() {
    let mut s = world();
    take(&mut s, "a");
    restore(&mut s, "a");
    let log = run(&mut s, "project.log", json!({"command": "project."}));
    let logged: Vec<_> = log["entries"].as_array().unwrap().iter().filter_map(|e| e["command"].as_str()).collect();
    for command in ["project.checkpoint", "project.restore"] {
        assert!(logged.contains(&command), "{logged:?}");
    }
}

/// A script that replaces a checkpoint and then fails has still replaced it, and that stays said.
#[test]
fn a_replaced_checkpoint_is_said_though_its_script_fails() {
    let mut s = world();
    take(&mut s, "a");
    let mark = s.notice_mark();
    let script = "layer.remove {\"layer\": \"Lakes\"}\nproject.checkpoint {\"name\": \"a\"}\nlayer.remove {\"layer\": \"no such\"}";
    assert!(s.run("script.run", &json!({"script": script})).is_err());
    assert!(layers(&s).contains(&"Lakes".to_string()));
    let said: Vec<_> = s.notices_since(mark).iter().map(|n| n.text.clone()).collect();
    assert!(said.iter().any(|t| t == "Checkpoint \"a\" was replaced."), "{said:?}");
}

#[test]
fn a_checkpoint_taken_before_save_as_keeps_the_new_name() {
    let dir = std::env::temp_dir().join(format!("rustgis-checkpoint-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = world();
    take(&mut s, "start");
    run(&mut s, "layer.remove", json!({"layer": "Lakes"}));
    run(&mut s, "project.saveAs", json!({"path": dir.join("Atlas.rgis")}));
    restore(&mut s, "start");
    assert_eq!(s.project.name, "Atlas");
    std::fs::remove_dir_all(dir).unwrap();
}

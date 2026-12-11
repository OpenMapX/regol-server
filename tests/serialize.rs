//! Golden tests for the Overpass JSON serialisation on the fixture GOL.
//! Regenerate the goldens with `UPDATE_GOLDEN=1 cargo test --test serialize`
//! and review the diff by hand.

mod common;

use regol_overpass::{compile_request, execute_groups};
use regol_server::overpass_json::{ResponseMeta, write_response};
use serde_json::Value;

const BBOX: &str = "(51.16,6.60,51.24,6.80)";

fn run(name: &str, selection: &str, output: &str) -> Value {
    let lib = common::fixture();
    let ql = format!("[out:json];{selection}{BBOX};out {output};");
    let request = compile_request(&ql, None).unwrap();
    let groups = execute_groups(&lib, request, &|| Ok(())).unwrap();
    let meta = ResponseMeta {
        generator: "regol-server test".into(),
        timestamp_osm_base: "2026-12-11T00:00:00Z".into(),
    };
    let mut bytes = Vec::new();
    write_response(&mut bytes, &meta, groups).unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(!elements(&value).is_empty(), "{ql} returned no elements");

    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(format!("{name}.json"));
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, serde_json::to_string_pretty(&value).unwrap() + "\n").unwrap();
    }
    let golden: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(value, golden, "{ql} differs from {}", path.display());
    value
}

fn elements(value: &Value) -> &Vec<Value> {
    value["elements"].as_array().unwrap()
}

fn assert_aligned(value: &Value, closed: bool) {
    let way = &elements(value)[0];
    let nodes = way["nodes"].as_array().unwrap();
    let geometry = way["geometry"].as_array().unwrap();
    assert!(nodes.len() > 2);
    assert_eq!(nodes.len(), geometry.len());
    if closed {
        assert_eq!(nodes.first(), nodes.last());
        assert_eq!(geometry.first(), geometry.last());
    }
}

#[test]
fn node_body() {
    let value = run("node_body", "node[amenity=fuel]", "body 1");
    let node = &elements(&value)[0];
    assert!(node["lat"].is_number() && node["lon"].is_number());
    assert!(node["tags"].is_object());
}

#[test]
fn node_tags_has_no_coords() {
    let value = run("node_tags", "node[amenity=fuel]", "tags 1");
    let node = &elements(&value)[0];
    assert!(node.get("lat").is_none() && node.get("lon").is_none());
    assert!(node["tags"].is_object());
}

#[test]
fn way_body_has_nodes_no_geometry() {
    let value = run("way_body", "way[amenity=fuel]", "body 1");
    let way = &elements(&value)[0];
    assert!(way["nodes"].is_array());
    assert!(way.get("geometry").is_none());
}

#[test]
fn way_body_geom_alignment() {
    assert_aligned(&run("way_geom", "way[amenity=fuel]", "body geom 1"), false);
}

#[test]
fn closed_way_alignment() {
    assert_aligned(
        &run("closed_way", "way[junction=roundabout]", "body geom 1"),
        true,
    );
}

#[test]
fn area_way_alignment() {
    assert_aligned(
        &run(
            "area_way",
            "way[highway=pedestrian][area=yes]",
            "body geom 1",
        ),
        true,
    );
}

#[test]
fn way_skel_has_nodes_no_tags() {
    let value = run("way_skel", "way[amenity=fuel]", "skel 1");
    let way = &elements(&value)[0];
    assert!(!way["nodes"].as_array().unwrap().is_empty());
    assert!(way.get("tags").is_none() && way.get("geometry").is_none());
}

#[test]
fn count_element() {
    let value = run("count", "nwr[amenity=fuel]", "count");
    let elements = elements(&value);
    assert_eq!(elements.len(), 1);
    let count = &elements[0];
    assert_eq!((&count["type"], &count["id"]), (&"count".into(), &0.into()));
    let tags = &count["tags"];
    let number = |key: &str| tags[key].as_str().unwrap().parse::<u64>().unwrap();
    assert!(number("nodes") > 0 && number("ways") > 0);
    assert_eq!(
        number("total"),
        number("nodes") + number("ways") + number("relations")
    );
}

#[test]
fn relation_body_members() {
    let value = run(
        "relation_body",
        "relation[public_transport=stop_area]",
        "body 1",
    );
    let members = elements(&value)[0]["members"].as_array().unwrap();
    assert!(!members.is_empty());
    assert!(members.iter().all(|m| m.get("geometry").is_none()));
}

#[test]
fn relation_geom_member_geometry() {
    let value = run(
        "relation_geom",
        "relation[type=multipolygon][building]",
        "body geom 1",
    );
    let members = elements(&value)[0]["members"].as_array().unwrap();
    assert!(
        members
            .iter()
            .filter(|m| m["type"] == "way")
            .all(|m| m["geometry"].is_array())
    );
}

#[test]
fn center_tags() {
    let value = run("center_tags", "way[amenity=fuel]", "center tags 1");
    let way = &elements(&value)[0];
    assert!(way["center"]["lat"].is_number());
    assert!(way.get("nodes").is_none() && way.get("geometry").is_none());
    assert!(way["tags"].is_object());
}

#[test]
fn limit_keeps_lowest_ids() {
    let limited = run("limit", "node[amenity=fuel]", "body 3");
    let all = run("unlimited", "node[amenity=fuel]", "ids");
    let ids = |value: &Value| {
        elements(value)
            .iter()
            .map(|e| e["id"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    let mut lowest = ids(&all);
    lowest.sort_unstable();
    lowest.truncate(3);
    assert_eq!(ids(&limited), lowest);
}

#[test]
fn strips_geodesk_tags() {
    let value = run(
        "synthetic",
        "relation[\"geodesk:missing_members\"]",
        "tags 1",
    );
    let tags = elements(&value)[0]["tags"].as_object().unwrap();
    assert!(!tags.is_empty());
    assert!(tags.keys().all(|key| !key.starts_with("geodesk:")));
}

#[test]
fn envelope() {
    let value = run("node_body", "node[amenity=fuel]", "body 1");
    assert_eq!(value["version"], 0.6);
    assert_eq!(value["osm3s"]["timestamp_osm_base"], "2026-12-11T00:00:00Z");
    assert!(
        value["osm3s"]["copyright"]
            .as_str()
            .unwrap()
            .contains("ODbL")
    );
    assert!(value.get("remark").is_none());
}

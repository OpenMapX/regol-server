//! Overpass JSON output for regol output groups.
//!
//! Elements are written to the output one by one; no JSON tree is built. The
//! detail and geometry rules follow Overpass: `ids` < `skel` < `body`, with
//! `tags` as its own level, and geometry only for an explicit `geom` or
//! `center`.

use std::io::{self, Write};

use regol::{Feature, FeatureType, Point, WayNode, source::Source};
use regol_overpass::{
    ExecutedGroup, GroupData, OutputDetail, OutputMode, feature_geometry, geometry::GeoGeometry,
};

pub const COPYRIGHT: &str = "The data included in this document is from www.openstreetmap.org. The data is made available under ODbL.";

/// Tags that GOL builders add and that are not OSM data.
const SYNTHETIC_TAG_PREFIX: &str = "geodesk:";

pub struct ResponseMeta {
    pub generator: String,
    pub timestamp_osm_base: String,
}

impl ResponseMeta {
    pub fn new(timestamp_osm_base: impl Into<String>) -> Self {
        Self {
            generator: crate::generator(),
            timestamp_osm_base: timestamp_osm_base.into(),
        }
    }
}

/// A way whose `nodes` and `geometry` would not describe the same vertices.
#[derive(Debug, thiserror::Error)]
#[error("way {0}: node IDs and geometry are not aligned")]
pub struct Misaligned(pub u64);

/// What each element of a group carries.
#[derive(Clone, Copy)]
struct Shape {
    detail: OutputDetail,
    mode: OutputMode,
    explicit_mode: bool,
}

impl Shape {
    /// `skel` and `body` carry node positions, way `nodes` and relation members.
    fn skeleton(self) -> bool {
        matches!(self.detail, OutputDetail::Skel | OutputDetail::Body)
    }

    fn tags(self) -> bool {
        matches!(self.detail, OutputDetail::Body | OutputDetail::Tags)
    }

    /// regol reports `geom` for an `out` without a mode; Overpass then emits no geometry.
    fn geom(self) -> bool {
        self.explicit_mode && self.mode == OutputMode::Geom
    }

    fn center(self) -> bool {
        self.explicit_mode && self.mode == OutputMode::Center
    }
}

/// Write a complete Overpass JSON response for the executed groups.
pub fn write_response<W: Write, S: Source>(
    out: &mut W,
    meta: &ResponseMeta,
    groups: Vec<ExecutedGroup<'_, S>>,
) -> io::Result<()> {
    header(out, meta)?;
    let mut first = true;
    for group in groups {
        let shape = Shape {
            detail: group.detail.unwrap_or(OutputDetail::Body),
            mode: group.mode,
            explicit_mode: group.explicit_mode,
        };
        match group.data {
            GroupData::Features(mut features) => {
                // Overpass order: nodes, ways, relations, each by ascending ID.
                // regol already sorts a limited group this way.
                features.sort_unstable_by_key(|feature| feature.id());
                for feature in features {
                    separator(out, &mut first)?;
                    element(out, feature, shape)?;
                }
            }
            GroupData::Count(counts) => {
                separator(out, &mut first)?;
                write!(
                    out,
                    "{{\"type\":\"count\",\"id\":0,\"tags\":{{\"nodes\":\"{}\",\"ways\":\"{}\",\"relations\":\"{}\"",
                    counts.nodes, counts.ways, counts.relations
                )?;
                if let Some(areas) = counts.areas {
                    write!(out, ",\"areas\":\"{areas}\"")?;
                }
                write!(out, ",\"total\":\"{}\"}}}}", counts.total)?;
            }
        }
    }
    out.write_all(b"]}")
}

/// Write a response with no elements and an Overpass runtime remark.
pub fn write_remark<W: Write>(out: &mut W, meta: &ResponseMeta, remark: &str) -> io::Result<()> {
    header(out, meta)?;
    out.write_all(b"],\"remark\":")?;
    json(out, remark)?;
    out.write_all(b"}")
}

fn header<W: Write>(out: &mut W, meta: &ResponseMeta) -> io::Result<()> {
    out.write_all(b"{\"version\":0.6,\"generator\":")?;
    json(out, &meta.generator)?;
    out.write_all(b",\"osm3s\":{\"timestamp_osm_base\":")?;
    json(out, &meta.timestamp_osm_base)?;
    out.write_all(b",\"copyright\":")?;
    json(out, COPYRIGHT)?;
    out.write_all(b"},\"elements\":[")
}

fn element<W: Write, S: Source>(
    out: &mut W,
    feature: Feature<'_, S>,
    shape: Shape,
) -> io::Result<()> {
    write!(
        out,
        "{{\"type\":\"{}\",\"id\":{}",
        type_name(feature.kind()),
        feature.id().id
    )?;
    match feature.kind() {
        FeatureType::Node => {
            if shape.skeleton() || shape.explicit_mode {
                out.write_all(b",")?;
                position(out, node_point(feature)?)?;
            }
        }
        FeatureType::Way => {
            if shape.center() {
                center(out, feature)?;
            }
            if shape.skeleton() || shape.geom() {
                let vertices = vertices(feature)?;
                if shape.skeleton() {
                    out.write_all(b",\"nodes\":[")?;
                    for (i, vertex) in vertices.iter().enumerate() {
                        if i > 0 {
                            out.write_all(b",")?;
                        }
                        let id = vertex
                            .id
                            .ok_or_else(|| io::Error::other("the GOL lacks way-node IDs"))?;
                        write!(out, "{id}")?;
                    }
                    out.write_all(b"]")?;
                }
                if shape.geom() {
                    out.write_all(b",\"geometry\":")?;
                    geometry(out, &vertices)?;
                }
            }
        }
        FeatureType::Relation => {
            if shape.center() {
                center(out, feature)?;
            }
            if shape.skeleton() {
                members(out, feature, shape.geom())?;
            }
        }
    }
    if shape.tags() {
        tags(out, feature)?;
    }
    out.write_all(b"}")
}

fn members<W: Write, S: Source>(
    out: &mut W,
    relation: Feature<'_, S>,
    geom: bool,
) -> io::Result<()> {
    out.write_all(b",\"members\":[")?;
    for (i, member) in relation.members().map_err(data)?.enumerate() {
        let member = member.map_err(data)?;
        if i > 0 {
            out.write_all(b",")?;
        }
        write!(
            out,
            "{{\"type\":\"{}\",\"ref\":{},\"role\":",
            type_name(member.feature.kind()),
            member.feature.id().id
        )?;
        json(out, member.role.as_ref())?;
        if geom {
            match member.feature.kind() {
                FeatureType::Node => {
                    out.write_all(b",")?;
                    position(out, node_point(member.feature)?)?;
                }
                FeatureType::Way => {
                    out.write_all(b",\"geometry\":")?;
                    geometry(out, &vertices(member.feature)?)?;
                }
                FeatureType::Relation => {}
            }
        }
        out.write_all(b"}")?;
    }
    out.write_all(b"]")
}

/// A way's vertices, read once so that `nodes` and `geometry` come from the
/// same sequence. regol re-adds an area's closing vertex with the first ID.
fn vertices<S: Source>(way: Feature<'_, S>) -> io::Result<Vec<WayNode>> {
    let vertices = way
        .way_nodes()
        .map_err(data)?
        .collect::<regol::Result<Vec<_>>>()
        .map_err(data)?;
    check_alignment(way, &vertices)?;
    Ok(vertices)
}

/// A closed way repeats its first ID and position at the end; an area is always closed.
fn check_alignment<S: Source>(way: Feature<'_, S>, vertices: &[WayNode]) -> io::Result<()> {
    let misaligned = || io::Error::other(Misaligned(way.id().id));
    let (Some(first), Some(last)) = (vertices.first(), vertices.last()) else {
        return Err(misaligned());
    };
    let closed_by_id = vertices.len() > 1 && first.id.is_some() && first.id == last.id;
    if (closed_by_id && first.point != last.point) || (way.is_area() && !closed_by_id) {
        return Err(misaligned());
    }
    Ok(())
}

fn geometry<W: Write>(out: &mut W, vertices: &[WayNode]) -> io::Result<()> {
    out.write_all(b"[")?;
    for (i, vertex) in vertices.iter().enumerate() {
        if i > 0 {
            out.write_all(b",")?;
        }
        out.write_all(b"{")?;
        position(out, vertex.point)?;
        out.write_all(b"}")?;
    }
    out.write_all(b"]")
}

fn center<W: Write, S: Source>(out: &mut W, feature: Feature<'_, S>) -> io::Result<()> {
    let GeoGeometry::Point {
        coordinates: [lon, lat],
    } = feature_geometry(feature, OutputMode::Center).map_err(data)?
    else {
        return Err(io::Error::other("regol returned a non-point centre"));
    };
    out.write_all(b",\"center\":{")?;
    lat_lon(out, lat, lon)?;
    out.write_all(b"}")
}

fn tags<W: Write, S: Source>(out: &mut W, feature: Feature<'_, S>) -> io::Result<()> {
    let mut tags = Vec::new();
    for tag in feature.tags().map_err(data)? {
        let tag = tag.map_err(data)?;
        if !tag.key.starts_with(SYNTHETIC_TAG_PREFIX) {
            tags.push(tag);
        }
    }
    if tags.is_empty() {
        return Ok(());
    }
    tags.sort_unstable_by(|a, b| a.key.cmp(&b.key));
    out.write_all(b",\"tags\":{")?;
    for (i, tag) in tags.iter().enumerate() {
        if i > 0 {
            out.write_all(b",")?;
        }
        json(out, tag.key.as_ref())?;
        out.write_all(b":")?;
        json(out, &tag.value.to_string())?;
    }
    out.write_all(b"}")
}

fn node_point<S: Source>(node: Feature<'_, S>) -> io::Result<Point> {
    node.point()
        .map_err(data)?
        .ok_or_else(|| io::Error::other(format!("node {} has no position", node.id().id)))
}

fn position<W: Write>(out: &mut W, point: Point) -> io::Result<()> {
    let [lon, lat] = regol_overpass::geometry::coordinates(&point);
    lat_lon(out, lat, lon)
}

fn lat_lon<W: Write>(out: &mut W, lat: f64, lon: f64) -> io::Result<()> {
    write!(out, "\"lat\":{lat:.7},\"lon\":{lon:.7}")
}

fn separator<W: Write>(out: &mut W, first: &mut bool) -> io::Result<()> {
    if !std::mem::take(first) {
        out.write_all(b",")?;
    }
    Ok(())
}

fn type_name(kind: FeatureType) -> &'static str {
    match kind {
        FeatureType::Node => "node",
        FeatureType::Way => "way",
        FeatureType::Relation => "relation",
    }
}

fn json<W: Write, T: serde::Serialize + ?Sized>(out: &mut W, value: &T) -> io::Result<()> {
    serde_json::to_writer(out, value).map_err(io::Error::other)
}

/// Keep the regol error inside the I/O error so callers can classify it.
fn data(error: regol::Error) -> io::Error {
    io::Error::other(error)
}

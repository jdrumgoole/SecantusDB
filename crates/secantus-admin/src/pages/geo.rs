//! The geo page (`routers/extras.py`): the geometries a sample of a
//! collection holds at a field with a `2dsphere` or `2d` index, drawn.
//!
//! **A plot, not a map.** The Python console drew on Leaflet with tiles
//! fetched from a tile server. This console makes no request to anywhere
//! but itself, so there are no tiles, no coastlines and no projection: the
//! page draws longitude across and latitude up on a plain grid, as an SVG
//! the server writes, and says so.
//!
//! **What reaches the page.** A stored geometry is whatever a client
//! stored. The page does not pass it on: [`geometry`] reads it into
//! numbers, and the SVG is written from those numbers alone. The only
//! text of a document on the page is its `_id`, in a `<title>` and a table
//! cell, escaped as every value of a template is. There is no script on
//! the page and nothing of a document in an attribute a browser runs.
//!
//! **Bounds.** The sample is one of [`SAMPLE_SIZES`], fetched a batch at a
//! time with only the geometry field (`$project`), and the server is given
//! [`client::SAMPLE_MAX_TIME_MS`] for it. At most [`MAX_VERTICES`] vertices
//! are drawn: a document whose geometry would pass that is counted and not
//! drawn, and once it is reached the rest of the sample is not fetched.

use std::fmt::Write as _;

use super::schema::chosen_size;
use super::*;

/// The sample sizes the page offers.
const SAMPLE_SIZES: [i64; 4] = [100, 200, 500, 1000];

/// The size when the address names none (the Python page's).
const DEFAULT_SIZE: i64 = 200;

/// The most vertices the plot holds.
const MAX_VERTICES: usize = 20_000;

/// The most documents the table under the plot lists.
const MAX_LISTED: usize = 100;

/// How deep a `GeometryCollection` may nest and still be read.
const MAX_NESTING: usize = 8;

/// The most characters of an `_id` shown for a shape.
const MAX_ID_CHARS: usize = 200;

/// The plot's width, in the SVG's own units, and the bounds of its height.
const WIDTH: f64 = 1000.0;
const MAX_HEIGHT: f64 = 640.0;
const MIN_HEIGHT: f64 = 240.0;

type Position = [f64; 2];

/// One thing to draw.
#[derive(Debug, Clone, PartialEq)]
enum Shape {
    Point(Position),
    Line(Vec<Position>),
    /// The rings: the outline, then the holes.
    Polygon(Vec<Vec<Position>>),
}

impl Shape {
    fn vertices(&self) -> usize {
        match self {
            Shape::Point(_) => 1,
            Shape::Line(line) => line.len(),
            Shape::Polygon(rings) => rings.iter().map(Vec::len).sum(),
        }
    }

    fn positions(&self) -> Box<dyn Iterator<Item = &Position> + '_> {
        match self {
            Shape::Point(at) => Box::new(std::iter::once(at)),
            Shape::Line(line) => Box::new(line.iter()),
            Shape::Polygon(rings) => Box::new(rings.iter().flatten()),
        }
    }
}

/// A number of any of BSON's four numeric types, if it is finite.
fn number(value: &Bson) -> Option<f64> {
    let n = match value {
        Bson::Double(n) => *n,
        Bson::Int32(n) => f64::from(*n),
        Bson::Int64(n) => *n as f64,
        Bson::Decimal128(n) => n.to_string().parse().ok()?,
        _ => return None,
    };
    n.is_finite().then_some(n)
}

/// A GeoJSON position: an array that starts with two numbers. (A third,
/// an altitude, is allowed and not drawn.)
fn position(value: &Bson) -> Option<Position> {
    match value {
        Bson::Array(items) if items.len() >= 2 => Some([number(&items[0])?, number(&items[1])?]),
        _ => None,
    }
}

fn positions(value: &Bson, at_least: usize) -> Option<Vec<Position>> {
    let items = value.as_array()?;
    let line: Vec<Position> = items.iter().map(position).collect::<Option<_>>()?;
    (line.len() >= at_least).then_some(line)
}

fn rings(value: &Bson) -> Option<Vec<Vec<Position>>> {
    let rings: Vec<Vec<Position>> = value
        .as_array()?
        .iter()
        .map(|ring| positions(ring, 3))
        .collect::<Option<_>>()?;
    (!rings.is_empty()).then_some(rings)
}

/// Each element of an array, read by `one`; `None` if any is not one.
fn each<T>(value: &Bson, one: impl Fn(&Bson) -> Option<T>) -> Option<Vec<T>> {
    value.as_array()?.iter().map(one).collect()
}

/// A legacy coordinate pair: an array of exactly two numbers, or a
/// document of exactly two numeric fields (the first is x, whatever the
/// fields are named).
fn legacy_pair(value: &Bson) -> Option<Position> {
    match value {
        Bson::Array(items) if items.len() == 2 => Some([number(&items[0])?, number(&items[1])?]),
        Bson::Document(pair) if pair.len() == 2 => {
            let mut numbers = pair.values().map(number);
            Some([numbers.next()??, numbers.next()??])
        }
        _ => None,
    }
}

/// What a stored value is, as geometry: the kind the page names it by and
/// the shapes to draw. `None` for anything that is not one of GeoJSON's
/// seven geometry types or a legacy pair. The kind is one of this
/// function's own words, never the document's text.
fn geometry(value: &Bson, nesting: usize) -> Option<(&'static str, Vec<Shape>)> {
    if let Some(at) = legacy_pair(value) {
        return Some(("legacy point", vec![Shape::Point(at)]));
    }
    let object = value.as_document()?;
    let kind = object.get_str("type").ok()?;
    if kind == "GeometryCollection" {
        if nesting >= MAX_NESTING {
            return None;
        }
        let mut shapes = Vec::new();
        for member in object.get_array("geometries").ok()? {
            shapes.extend(geometry(member, nesting + 1)?.1);
        }
        return Some(("GeometryCollection", shapes));
    }
    let coordinates = object.get("coordinates")?;
    Some(match kind {
        "Point" => ("Point", vec![Shape::Point(position(coordinates)?)]),
        "MultiPoint" => (
            "MultiPoint",
            each(coordinates, position)?
                .into_iter()
                .map(Shape::Point)
                .collect(),
        ),
        "LineString" => ("LineString", vec![Shape::Line(positions(coordinates, 2)?)]),
        "MultiLineString" => (
            "MultiLineString",
            each(coordinates, |line| positions(line, 2))?
                .into_iter()
                .map(Shape::Line)
                .collect(),
        ),
        "Polygon" => ("Polygon", vec![Shape::Polygon(rings(coordinates)?)]),
        "MultiPolygon" => (
            "MultiPolygon",
            each(coordinates, rings)?
                .into_iter()
                .map(Shape::Polygon)
                .collect(),
        ),
        _ => return None,
    })
}

/// The values at the dotted `path` of `doc`, as the server's indexes find
/// them: through embedded documents, and through each element of an array
/// on the way.
fn values_at<'a>(doc: &'a Document, path: &str, found: &mut Vec<&'a Bson>) {
    let (head, rest) = match path.split_once('.') {
        Some((head, rest)) => (head, Some(rest)),
        None => (path, None),
    };
    let Some(value) = doc.get(head) else { return };
    match rest {
        None => found.push(value),
        Some(rest) => match value {
            Bson::Document(inner) => values_at(inner, rest, found),
            Bson::Array(items) => {
                for item in items {
                    if let Bson::Document(inner) = item {
                        values_at(inner, rest, found);
                    }
                }
            }
            _ => {}
        },
    }
}

/// The geometries of one stored value: the value itself, or, where a field
/// holds an array of them (a multikey index), each element.
fn geometries(value: &Bson) -> Option<(&'static str, Vec<Shape>)> {
    if let Some(one) = geometry(value, 0) {
        return Some(one);
    }
    let items = value.as_array()?;
    let mut kind = None;
    let mut shapes = Vec::new();
    for item in items {
        let (one, more) = geometry(item, 0)?;
        kind = Some(match kind {
            None => one,
            Some(kind) if kind == one => one,
            Some(_) => "several",
        });
        shapes.extend(more);
    }
    kind.map(|kind| (kind, shapes))
}

/// A sampled document's geometry.
#[derive(Debug, Clone, PartialEq)]
struct Feature {
    id: Bson,
    kind: &'static str,
    shapes: Vec<Shape>,
}

/// What a sample holds at the field, as far as it was read.
#[derive(Debug, Default)]
struct Gathered {
    features: Vec<Feature>,
    vertices: usize,
    /// Documents read.
    docs: usize,
    /// Documents with nothing at the field.
    absent: usize,
    /// Documents whose value at the field is not a geometry the page draws.
    unread: usize,
    /// Documents not drawn because [`MAX_VERTICES`] would have been passed.
    over: usize,
}

impl Gathered {
    /// Take one document. Whether another is wanted.
    fn document(&mut self, doc: &Document, field: &str) -> bool {
        self.docs += 1;
        let mut found = Vec::new();
        values_at(doc, field, &mut found);
        if found.is_empty() {
            self.absent += 1;
            return true;
        }
        let mut kind = None;
        let mut shapes = Vec::new();
        for value in found {
            match geometries(value) {
                Some((one, more)) => {
                    kind = Some(match kind {
                        None => one,
                        Some(kind) if kind == one => one,
                        Some(_) => "several",
                    });
                    shapes.extend(more);
                }
                None => {
                    self.unread += 1;
                    return true;
                }
            }
        }
        let vertices: usize = shapes.iter().map(Shape::vertices).sum();
        if vertices == 0 {
            // An empty MultiPoint or GeometryCollection: nothing to draw.
            self.unread += 1;
            return true;
        }
        if self.vertices + vertices > MAX_VERTICES {
            self.over += 1;
            // Full, or nearly: a later document could only be a small one.
            return self.vertices < MAX_VERTICES;
        }
        self.vertices += vertices;
        self.features.push(Feature {
            id: doc.get("_id").cloned().unwrap_or(Bson::Null),
            kind: kind.unwrap_or("several"),
            shapes,
        });
        self.vertices < MAX_VERTICES
    }
}

/// A step of the grid that gives about eight lines across `span`: 1, 2 or
/// 5 times a power of ten.
fn grid_step(span: f64) -> f64 {
    let rough = span / 8.0;
    let power = 10f64.powf(rough.log10().floor());
    let unit = rough / power;
    let nice = if unit <= 1.0 {
        1.0
    } else if unit <= 2.0 {
        2.0
    } else if unit <= 5.0 {
        5.0
    } else {
        10.0
    };
    nice * power
}

/// A coordinate as a grid label: no more decimals than the step needs.
fn label(value: f64, step: f64) -> String {
    let decimals = (-step.log10().floor()).clamp(0.0, 9.0) as usize;
    // Never "-0".
    let value = if value == 0.0 { 0.0 } else { value };
    format!("{value:.decimals$}")
}

/// The plot: its size, its grid and its shapes, in the SVG's own units.
/// `None` when there is nothing to draw.
fn plot(features: &[Feature]) -> Option<Value> {
    let mut all = features
        .iter()
        .flat_map(|f| f.shapes.iter())
        .flat_map(|s| s.positions());
    let first = all.next()?;
    let (mut west, mut east, mut south, mut north) = (first[0], first[0], first[1], first[1]);
    for at in all {
        west = west.min(at[0]);
        east = east.max(at[0]);
        south = south.min(at[1]);
        north = north.max(at[1]);
    }
    // Room around the shapes; a single point gets a degree each way.
    let pad = |low: f64, high: f64| {
        let span = high - low;
        let margin = if span > 0.0 { span * 0.05 } else { 1.0 };
        (low - margin, high + margin)
    };
    let (mut west, mut east) = pad(west, east);
    let (mut south, mut north) = pad(south, north);
    // One scale both ways. Too tall or too flat a plot is widened in the
    // data, never stretched.
    let mut scale = WIDTH / (east - west);
    let mut height = (north - south) * scale;
    if height > MAX_HEIGHT {
        scale = MAX_HEIGHT / (north - south);
        height = MAX_HEIGHT;
        let middle = (west + east) / 2.0;
        (west, east) = (middle - WIDTH / scale / 2.0, middle + WIDTH / scale / 2.0);
    } else if height < MIN_HEIGHT {
        height = MIN_HEIGHT;
        let middle = (south + north) / 2.0;
        (south, north) = (middle - height / scale / 2.0, middle + height / scale / 2.0);
    }
    let x = |lon: f64| (lon - west) * scale;
    let y = |lat: f64| (north - lat) * scale;

    let step = grid_step((east - west).max(north - south));
    let mut grid = Vec::new();
    let lines = |low: f64, high: f64| {
        let first = (low / step).ceil() as i64;
        let last = (high / step).floor() as i64;
        // (About eight by construction; the cap is for a span no step fits.)
        (first..=last).take(64).map(move |i| i as f64 * step)
    };
    for lon in lines(west, east) {
        grid.push(json!({"upright": true, "at": round(x(lon)), "label": label(lon, step)}));
    }
    for lat in lines(south, north) {
        grid.push(json!({"upright": false, "at": round(y(lat)), "label": label(lat, step)}));
    }

    let (mut polygons, mut lines, mut points) = (Vec::new(), Vec::new(), Vec::new());
    for feature in features {
        let id: String = id_display(&feature.id).chars().take(MAX_ID_CHARS).collect();
        for shape in &feature.shapes {
            match shape {
                Shape::Point(at) => {
                    points.push(json!({"x": round(x(at[0])), "y": round(y(at[1])), "id": id}));
                }
                Shape::Line(line) => {
                    let mut path = String::new();
                    for at in line {
                        let _ = write!(path, "{},{} ", round(x(at[0])), round(y(at[1])));
                    }
                    lines.push(json!({"points": path.trim_end(), "id": id}));
                }
                Shape::Polygon(rings) => {
                    let mut path = String::new();
                    for ring in rings {
                        for (i, at) in ring.iter().enumerate() {
                            let _ = write!(
                                path,
                                "{}{} {} ",
                                if i == 0 { "M" } else { "L" },
                                round(x(at[0])),
                                round(y(at[1]))
                            );
                        }
                        path.push_str("Z ");
                    }
                    polygons.push(json!({"d": path.trim_end(), "id": id}));
                }
            }
        }
    }
    Some(json!({
        "width": WIDTH,
        "height": round(height),
        "grid": grid,
        "polygons": polygons,
        "lines": lines,
        "points": points,
        "west": label(west, step / 10.0),
        "east": label(east, step / 10.0),
        "south": label(south, step / 10.0),
        "north": label(north, step / 10.0),
    }))
}

/// A coordinate of the SVG, to a tenth of a unit.
fn round(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

/// The fields of a collection that have a geo index, each with the kind
/// of its index (`2dsphere` or `2d`), in the order the indexes list them.
fn geo_fields(indexes: &[Document]) -> Vec<(String, String)> {
    let mut fields: Vec<(String, String)> = Vec::new();
    for index in indexes {
        let Ok(key) = index.get_document("key") else {
            continue;
        };
        for (field, kind) in key {
            if let Bson::String(kind) = kind {
                if (kind == "2dsphere" || kind == "2d") && !fields.iter().any(|(f, _)| f == field) {
                    fields.push((field.clone(), kind.clone()));
                }
            }
        }
    }
    fields
}

fn counted(n: usize, one: &str, many: &str) -> String {
    format!(
        "{} {}",
        format::format_count(n as i64),
        if n == 1 { one } else { many }
    )
}

impl Pages {
    /// `GET /db/{db}/{coll}/geo?field=&size=`.
    pub(super) fn geo_page(
        &self,
        visit: &Visit,
        request: &Request,
        db: &str,
        coll: &str,
    ) -> Result<Response, PageError> {
        let size = chosen_size(request.query("size"), &SAMPLE_SIZES, DEFAULT_SIZE);
        let mut status = 200;
        let mut errors = Vec::new();
        let fields = match client::list_indexes(visit.conn, db, coll) {
            Ok(indexes) => geo_fields(&indexes),
            Err(e) => {
                let (refused, message) = refusal(e)?;
                log::warn!(
                    "admin console: the indexes of {db:?}.{coll:?} were refused: {message:?}"
                );
                status = refused;
                errors.push(message);
                Vec::new()
            }
        };
        // The field the address names, if it is one of them: nothing else
        // is ever asked of the server as a path.
        let asked = request.query("field").unwrap_or_default();
        let field = fields
            .iter()
            .find(|(field, _)| field == asked)
            .or(fields.first())
            .cloned();
        let mut gathered = Gathered::default();
        let mut read_to_the_end = true;
        if let Some((field, _)) = &field {
            let mut projection = Document::new();
            projection.insert(field.as_str(), 1);
            let conn = visit.conn.another();
            let sampled =
                client::sample_each(&*conn, db, coll, size, Some(&projection), &mut |doc| {
                    gathered.document(doc, field)
                });
            match sampled {
                Ok(whole) => read_to_the_end = whole,
                Err(e) => {
                    let (refused, message) = refusal(e)?;
                    log::warn!(
                        "admin console: a sample of {db:?}.{coll:?} was refused: {message:?}"
                    );
                    status = refused;
                    errors.push(message);
                    gathered = Gathered::default();
                }
            }
        }
        let mut notes = Vec::new();
        if gathered.absent > 0 {
            notes.push(format!(
                "{} nothing at the field.",
                match gathered.absent {
                    1 => "1 sampled document has".to_string(),
                    n => format!("{} sampled documents have", format::format_count(n as i64)),
                }
            ));
        }
        if gathered.unread > 0 {
            notes.push(format!(
                "{} there that is not a geometry this page draws (a GeoJSON geometry or a \
                 legacy coordinate pair, of finite numbers).",
                match gathered.unread {
                    1 => "1 sampled document has a value".to_string(),
                    n => format!(
                        "{} sampled documents have a value",
                        format::format_count(n as i64)
                    ),
                }
            ));
        }
        if gathered.over > 0 {
            notes.push(format!(
                "The plot holds at most {} vertices. {} not drawn because it would have held \
                 more.",
                format::format_count(MAX_VERTICES as i64),
                match gathered.over {
                    1 => "1 document was".to_string(),
                    n => format!("{} documents were", format::format_count(n as i64)),
                },
            ));
        }
        if !read_to_the_end {
            notes.push(format!(
                "The plot is full ({} vertices): the rest of the sample was not read.",
                format::format_count(MAX_VERTICES as i64),
            ));
        }
        let listed: Vec<Value> = gathered
            .features
            .iter()
            .take(MAX_LISTED)
            .map(|feature| {
                json!({
                    "id": id_display(&feature.id).chars().take(MAX_ID_CHARS).collect::<String>(),
                    "token": pagination::encode_id(&feature.id).ok(),
                    "kind": feature.kind,
                    "vertices": feature.shapes.iter().map(Shape::vertices).sum::<usize>(),
                })
            })
            .collect();
        self.page(
            visit,
            status,
            "pages/geo.html",
            &format!("Geo plot of {db}.{coll}"),
            "databases",
            json!({
                "db_name": db,
                "coll_name": coll,
                "size": size,
                "sizes": SAMPLE_SIZES,
                "errors": errors,
                "fields": fields
                    .iter()
                    .map(|(name, kind)| json!({"name": name, "kind": kind}))
                    .collect::<Vec<_>>(),
                "field": field.as_ref().map(|(name, _)| name),
                "field_kind": field.as_ref().map(|(_, kind)| kind),
                "sampled": gathered.docs,
                "drawn": counted(gathered.features.len(), "document", "documents"),
                "vertices": counted(gathered.vertices, "vertex", "vertices"),
                "notes": notes,
                "plot": plot(&gathered.features),
                "listed": listed,
                "more_listed": gathered.features.len().saturating_sub(MAX_LISTED),
                "max_seconds": client::SAMPLE_MAX_TIME_MS / 1000,
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn read(value: Bson) -> Option<(&'static str, Vec<Shape>)> {
        geometry(&value, 0)
    }

    #[test]
    fn each_geojson_type_and_a_legacy_pair_is_read_into_numbers() {
        assert_eq!(
            read(Bson::Document(
                doc! {"type": "Point", "coordinates": [1.5, -2_i32]}
            )),
            Some(("Point", vec![Shape::Point([1.5, -2.0])]))
        );
        // An altitude is allowed and not drawn; any numeric type is a number.
        assert_eq!(
            read(Bson::Document(doc! {"type": "Point", "coordinates":
            [1_i64, Bson::Decimal128("2.5".parse().unwrap()), 99.0]})),
            Some(("Point", vec![Shape::Point([1.0, 2.5])]))
        );
        assert_eq!(
            read(Bson::Document(
                doc! {"type": "MultiPoint", "coordinates": [[1, 2], [3, 4]]}
            )),
            Some((
                "MultiPoint",
                vec![Shape::Point([1.0, 2.0]), Shape::Point([3.0, 4.0])]
            ))
        );
        assert_eq!(
            read(Bson::Document(
                doc! {"type": "LineString", "coordinates": [[0, 0], [1, 1]]}
            )),
            Some((
                "LineString",
                vec![Shape::Line(vec![[0.0, 0.0], [1.0, 1.0]])]
            ))
        );
        assert_eq!(
            read(Bson::Document(doc! {"type": "MultiLineString",
            "coordinates": [[[0, 0], [1, 1]], [[2, 2], [3, 3]]]}))
            .map(|(kind, shapes)| (kind, shapes.len())),
            Some(("MultiLineString", 2))
        );
        let square = vec![[0.0, 0.0], [0.0, 4.0], [4.0, 4.0], [0.0, 0.0]];
        let hole = vec![[1.0, 1.0], [1.0, 2.0], [2.0, 2.0], [1.0, 1.0]];
        assert_eq!(
            read(Bson::Document(doc! {"type": "Polygon", "coordinates": [
            [[0, 0], [0, 4], [4, 4], [0, 0]], [[1, 1], [1, 2], [2, 2], [1, 1]]]})),
            Some(("Polygon", vec![Shape::Polygon(vec![square.clone(), hole])]))
        );
        assert_eq!(
            read(Bson::Document(
                doc! {"type": "MultiPolygon", "coordinates": [
                [[[0, 0], [0, 4], [4, 4], [0, 0]]], [[[0, 0], [0, 4], [4, 4], [0, 0]]]]}
            )),
            Some((
                "MultiPolygon",
                vec![
                    Shape::Polygon(vec![square.clone()]),
                    Shape::Polygon(vec![square])
                ]
            ))
        );
        assert_eq!(
            read(Bson::Document(
                doc! {"type": "GeometryCollection", "geometries": [
                {"type": "Point", "coordinates": [1, 2]},
                {"type": "LineString", "coordinates": [[0, 0], [1, 1]]}]}
            ))
            .map(|(kind, shapes)| (kind, shapes.len())),
            Some(("GeometryCollection", 2))
        );
        // Legacy pairs: an array of two, a document of two.
        assert_eq!(
            read(Bson::Array(vec![Bson::Int32(3), Bson::Double(4.5)])),
            Some(("legacy point", vec![Shape::Point([3.0, 4.5])]))
        );
        assert_eq!(
            read(Bson::Document(doc! {"lng": -73.9, "lat": 40.7})),
            Some(("legacy point", vec![Shape::Point([-73.9, 40.7])]))
        );
    }

    #[test]
    fn what_is_not_a_geometry_is_not_read_as_one() {
        for value in [
            Bson::Null,
            Bson::String("Point".into()),
            Bson::Document(doc! {}),
            Bson::Document(doc! {"type": "Point"}),
            Bson::Document(doc! {"type": "Point", "coordinates": ["1", "2"]}),
            Bson::Document(doc! {"type": "Point", "coordinates": [1]}),
            Bson::Document(doc! {"type": "Point", "coordinates": [f64::NAN, 1.0]}),
            Bson::Document(doc! {"type": "Point", "coordinates": [f64::INFINITY, 1.0]}),
            Bson::Document(doc! {"type": "point", "coordinates": [1, 2]}),
            Bson::Document(doc! {"type": "<script>alert(1)</script>", "coordinates": [1, 2]}),
            Bson::Document(doc! {"type": 7, "coordinates": [1, 2]}),
            Bson::Document(doc! {"type": "LineString", "coordinates": [[0, 0]]}),
            Bson::Document(doc! {"type": "LineString", "coordinates": [[0, 0], "x"]}),
            Bson::Document(doc! {"type": "Polygon", "coordinates": []}),
            Bson::Document(doc! {"type": "Polygon", "coordinates": [[[0, 0], [1, 1]]]}),
            Bson::Document(doc! {"type": "GeometryCollection"}),
            Bson::Document(doc! {"type": "GeometryCollection", "geometries": [1]}),
            Bson::Document(doc! {"x": 1, "y": "2"}),
            Bson::Document(doc! {"x": 1, "y": 2, "z": 3}),
            Bson::Array(vec![Bson::Int32(1)]),
            Bson::Array(vec![Bson::Int32(1), Bson::Int32(2), Bson::Int32(3)]),
        ] {
            assert_eq!(read(value.clone()), None, "{value}");
        }
        // A collection nested deeper than is read.
        let mut nested = doc! {"type": "Point", "coordinates": [1, 2]};
        for _ in 0..MAX_NESTING {
            nested = doc! {"type": "GeometryCollection", "geometries": [nested]};
        }
        assert!(read(Bson::Document(nested.clone())).is_some());
        let deeper = doc! {"type": "GeometryCollection", "geometries": [nested]};
        assert_eq!(read(Bson::Document(deeper)), None);
    }

    #[test]
    fn a_field_is_found_through_documents_and_arrays() {
        let doc = doc! {
            "loc": [1, 2],
            "a": {"b": {"type": "Point", "coordinates": [3, 4]}},
            "stops": [{"at": [5, 6]}, {"at": [7, 8]}, 9, {"other": 1}],
            "a.b": "a field named with a dot is not the path",
        };
        let at = |path: &str| {
            let mut found = Vec::new();
            values_at(&doc, path, &mut found);
            found.into_iter().cloned().collect::<Vec<Bson>>()
        };
        assert_eq!(at("loc"), [Bson::Array(vec![1.into(), 2.into()])]);
        assert_eq!(at("a.b").len(), 1);
        assert!(at("a.b")[0].as_document().is_some());
        assert_eq!(at("stops.at").len(), 2);
        assert!(at("missing").is_empty() && at("loc.x").is_empty() && at("a.c.d").is_empty());
    }

    fn point(id: i32, lon: f64, lat: f64) -> Document {
        doc! {"_id": id, "loc": {"type": "Point", "coordinates": [lon, lat]}}
    }

    #[test]
    fn documents_are_gathered_counted_and_capped_by_vertices() {
        let mut gathered = Gathered::default();
        assert!(gathered.document(&point(1, 1.0, 2.0), "loc"));
        assert!(gathered.document(&doc! {"_id": 2}, "loc"));
        assert!(gathered.document(&doc! {"_id": 3, "loc": "nowhere"}, "loc"));
        assert!(gathered.document(
            &doc! {"_id": 4, "loc": {"type": "MultiPoint", "coordinates": []}},
            "loc"
        ));
        // An array of geometries at the field: one document, its shapes.
        assert!(gathered.document(
            &doc! {"_id": 5, "loc": [
            {"type": "Point", "coordinates": [1, 1]},
            {"type": "LineString", "coordinates": [[0, 0], [1, 1]]}]},
            "loc"
        ));
        assert_eq!(
            (
                gathered.docs,
                gathered.absent,
                gathered.unread,
                gathered.over
            ),
            (5, 1, 2, 0)
        );
        assert_eq!(gathered.vertices, 4);
        let kinds: Vec<&str> = gathered.features.iter().map(|f| f.kind).collect();
        assert_eq!(kinds, ["Point", "several"]);

        // A geometry that would pass the cap is not drawn; a smaller one
        // after it still is; at the cap, no more is wanted.
        let line = |n: usize| {
            let coordinates: Vec<Bson> = (0..n)
                .map(|i| Bson::Array(vec![Bson::Double(i as f64 / 1000.0), Bson::Int32(0)]))
                .collect();
            doc! {"_id": n as i64, "loc": {"type": "LineString", "coordinates": coordinates}}
        };
        let mut gathered = Gathered::default();
        assert!(gathered.document(&line(MAX_VERTICES - 10), "loc"));
        assert!(gathered.document(&line(11), "loc"));
        assert_eq!((gathered.over, gathered.features.len()), (1, 1));
        assert!(!gathered.document(&line(10), "loc"));
        assert_eq!(
            (gathered.vertices, gathered.features.len()),
            (MAX_VERTICES, 2)
        );
        assert!(!gathered.document(&point(9, 0.0, 0.0), "loc"));
        assert_eq!(gathered.over, 2);
    }

    #[test]
    fn the_plot_fits_its_shapes_on_one_scale_with_north_up() {
        let mut gathered = Gathered::default();
        gathered.document(&point(1, -10.0, 0.0), "loc");
        gathered.document(&point(2, 10.0, 5.0), "loc");
        let plot = plot(&gathered.features).unwrap();
        assert_eq!(plot["width"], 1000.0);
        let points = plot["points"].as_array().unwrap();
        let at = |i: usize| {
            (
                points[i]["x"].as_f64().unwrap(),
                points[i]["y"].as_f64().unwrap(),
            )
        };
        // West is left, north is up.
        assert!(at(0).0 < at(1).0 && at(0).1 > at(1).1);
        // One scale: 20 degrees across and 5 up are 4 to 1 on the page.
        let (dx, dy) = (at(1).0 - at(0).0, at(0).1 - at(1).1);
        assert!((dx / dy - 4.0).abs() < 0.01, "{dx} {dy}");
        // Everything is inside the plot.
        let height = plot["height"].as_f64().unwrap();
        for i in 0..2 {
            assert!(at(i).0 > 0.0 && at(i).0 < 1000.0 && at(i).1 > 0.0 && at(i).1 < height);
        }
        assert!((MIN_HEIGHT..=MAX_HEIGHT).contains(&height));
        let labels: Vec<&str> = plot["grid"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line["label"].as_str().unwrap())
            .collect();
        assert!(labels.contains(&"-10") && labels.contains(&"0") && labels.contains(&"5"));
        assert!(!labels.contains(&"-0"));

        // One point alone is in the middle of a plot of a degree each way.
        let mut gathered = Gathered::default();
        gathered.document(&point(1, 151.2, -33.9), "loc");
        let plot = super::plot(&gathered.features).unwrap();
        assert_eq!(plot["points"][0]["x"], 500.0);
        // A tall shape is fitted by height, not stretched.
        let mut gathered = Gathered::default();
        gathered.document(&point(1, 0.0, -80.0), "loc");
        gathered.document(&point(2, 1.0, 80.0), "loc");
        let plot = super::plot(&gathered.features).unwrap();
        assert_eq!(plot["height"], MAX_HEIGHT);
        // Nothing to draw: no plot.
        assert!(super::plot(&[]).is_none());
    }

    #[test]
    fn a_shape_is_written_as_numbers_and_its_id_as_text() {
        let hostile = "\"><script>alert(1)</script>";
        let mut gathered = Gathered::default();
        gathered.document(
            &doc! {"_id": hostile, "loc": {"type": "Polygon", "coordinates": [
            [[0, 0], [0, 4], [4, 4], [0, 0]], [[1, 1], [1, 2], [2, 2], [1, 1]]]}},
            "loc",
        );
        gathered.document(
            &doc! {"_id": "x".repeat(5000), "loc": {"type": "LineString",
            "coordinates": [[0, 0], [4, 4]]}},
            "loc",
        );
        let plot = plot(&gathered.features).unwrap();
        let d = plot["polygons"][0]["d"].as_str().unwrap();
        assert!(d.starts_with('M') && d.ends_with('Z') && d.matches('Z').count() == 2);
        assert!(
            d.chars()
                .all(|c| c.is_ascii_digit() || " .MLZ-".contains(c)),
            "{d}"
        );
        let points = plot["lines"][0]["points"].as_str().unwrap();
        assert!(points
            .chars()
            .all(|c| c.is_ascii_digit() || " .,-".contains(c)));
        // The id is the document's text, for the template to escape; a
        // long one is cut.
        assert_eq!(plot["polygons"][0]["id"], hostile);
        assert_eq!(plot["lines"][0]["id"].as_str().unwrap().len(), MAX_ID_CHARS);
    }

    #[test]
    fn the_geo_fields_are_those_of_the_2dsphere_and_2d_indexes() {
        let indexes = [
            doc! {"name": "_id_", "key": {"_id": 1}},
            doc! {"name": "a", "key": {"kind": 1, "loc": "2dsphere"}},
            doc! {"name": "b", "key": {"legacy": "2d", "loc": "2dsphere"}},
            doc! {"name": "c", "key": {"words": "text", "h": "hashed"}},
            doc! {"name": "d", "key": {"a.b": "2dsphere"}},
            doc! {"name": "broken"},
        ];
        assert_eq!(
            geo_fields(&indexes),
            [
                ("loc".to_string(), "2dsphere".to_string()),
                ("legacy".to_string(), "2d".to_string()),
                ("a.b".to_string(), "2dsphere".to_string()),
            ]
        );
    }

    #[test]
    fn the_grid_has_about_eight_lines_at_round_numbers() {
        for (span, step) in [
            (360.0, 50.0),
            (22.0, 5.0),
            (2.2, 0.5),
            (0.01, 0.002),
            (8.0, 1.0),
            (16.0, 2.0),
            (100_000.0, 20_000.0),
        ] {
            assert!((grid_step(span) - step).abs() < step * 1e-9, "{span}");
        }
        assert_eq!(label(12.5, 0.5), "12.5");
        assert_eq!(label(-10.0, 5.0), "-10");
        assert_eq!(label(-0.0, 1.0), "0");
        assert_eq!(label(0.004, 0.002), "0.004");
    }
}

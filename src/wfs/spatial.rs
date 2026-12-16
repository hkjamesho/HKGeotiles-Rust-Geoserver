use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use dashmap::DashMap;
use rstar::{
    AABB, RTree,
    primitives::{GeomWithData, Rectangle},
};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use tokio::sync::OnceCell;

use super::schema::LayerSchema;
use crate::error::{AppError, AppResult};

pub type Bbox = [f64; 4];

type Entry = GeomWithData<Rectangle<[f64; 2]>, usize>;

/// A GeoJSON layer held in memory: raw feature JSON (re-emitted verbatim) plus an R-tree of
/// feature envelopes for BBOX queries.
pub struct LayerIndex {
    pub features: Vec<Box<RawValue>>,
    pub envelopes: Vec<Option<Bbox>>,
    tree: RTree<Entry>,
    schema: OnceLock<Arc<LayerSchema>>,
}

#[derive(Deserialize)]
struct RawCollection {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    features: Option<Vec<Box<RawValue>>>,
}

#[derive(Deserialize)]
struct GeometryOnly {
    #[serde(default)]
    geometry: Option<Value>,
}

impl LayerIndex {
    pub fn from_slice(bytes: &[u8]) -> AppResult<Self> {
        let parsed: RawCollection = serde_json::from_slice(bytes)
            .map_err(|e| AppError::bad_request(format!("invalid GeoJSON: {e}")))?;
        let features = match (parsed.kind.as_deref(), parsed.features) {
            (_, Some(features)) => features,
            (Some("Feature"), None) => {
                let raw = std::str::from_utf8(bytes)
                    .map_err(|_| AppError::bad_request("GeoJSON is not UTF-8"))?;
                vec![RawValue::from_string(raw.trim().to_owned())?]
            }
            _ => {
                return Err(AppError::bad_request(
                    "GeoJSON must be a FeatureCollection or Feature",
                ));
            }
        };
        let mut envelopes = Vec::with_capacity(features.len());
        let mut entries = Vec::with_capacity(features.len());
        for (index, raw) in features.iter().enumerate() {
            let geometry: GeometryOnly = serde_json::from_str(raw.get())
                .map_err(|e| AppError::bad_request(format!("invalid feature {index}: {e}")))?;
            let bbox = geometry.geometry.as_ref().and_then(geometry_bbox);
            if let Some([minx, miny, maxx, maxy]) = bbox {
                entries.push(GeomWithData::new(
                    Rectangle::from_corners([minx, miny], [maxx, maxy]),
                    index,
                ));
            }
            envelopes.push(bbox);
        }
        Ok(Self {
            features,
            envelopes,
            tree: RTree::bulk_load(entries),
            schema: OnceLock::new(),
        })
    }

    pub fn load(path: &Path) -> AppResult<Self> {
        let bytes = std::fs::read(path).map_err(|e| {
            AppError::internal(format!("cannot read GeoJSON {}: {e}", path.display()))
        })?;
        Self::from_slice(&bytes)
    }

    /// Indices of features whose envelope intersects `bbox` (all features when `None`), in file
    /// order so that paging is stable.
    pub fn query(&self, bbox: Option<Bbox>) -> Vec<usize> {
        match bbox {
            None => (0..self.features.len()).collect(),
            Some([minx, miny, maxx, maxy]) => {
                let envelope = AABB::from_corners([minx, miny], [maxx, maxy]);
                let mut hits: Vec<usize> = self
                    .tree
                    .locate_in_envelope_intersecting(&envelope)
                    .map(|entry| entry.data)
                    .collect();
                hits.sort_unstable();
                hits
            }
        }
    }

    /// Property schema, inferred once per loaded layer (call from a blocking context).
    pub fn schema(&self) -> Arc<LayerSchema> {
        self.schema
            .get_or_init(|| Arc::new(LayerSchema::infer(&self.features)))
            .clone()
    }

    pub fn len(&self) -> usize {
        self.features.len()
    }

    pub fn is_empty(&self) -> bool {
        self.features.is_empty()
    }
}

/// Lazily loaded, shared layer indexes keyed by layer id.
#[derive(Default)]
pub struct SpatialCache {
    layers: DashMap<String, Arc<OnceCell<Arc<LayerIndex>>>>,
}

impl SpatialCache {
    pub async fn get(&self, layer_id: &str, path: PathBuf) -> AppResult<Arc<LayerIndex>> {
        let cell = self
            .layers
            .entry(layer_id.to_owned())
            .or_insert_with(|| Arc::new(OnceCell::new()))
            .clone();
        let index = cell
            .get_or_try_init(|| async move {
                let index = tokio::task::spawn_blocking(move || LayerIndex::load(&path)).await??;
                Ok::<_, AppError>(Arc::new(index))
            })
            .await?;
        Ok(index.clone())
    }

    pub fn invalidate(&self, layer_id: &str) {
        self.layers.remove(layer_id);
    }

    pub fn clear(&self) -> usize {
        let count = self.len();
        self.layers.clear();
        count
    }

    pub fn len(&self) -> usize {
        self.layers
            .iter()
            .filter(|entry| entry.value().initialized())
            .count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Envelope of a GeoJSON geometry object (including GeometryCollections).
pub fn geometry_bbox(geometry: &Value) -> Option<Bbox> {
    let mut bbox: Option<Bbox> = None;
    visit_positions(geometry, &mut |x, y| {
        bbox = Some(match bbox {
            None => [x, y, x, y],
            Some([a, b, c, d]) => [a.min(x), b.min(y), c.max(x), d.max(y)],
        });
    });
    bbox
}

pub fn visit_positions(geometry: &Value, f: &mut impl FnMut(f64, f64)) {
    if let Some(geometries) = geometry.get("geometries").and_then(Value::as_array) {
        for child in geometries {
            visit_positions(child, f);
        }
    }
    if let Some(coords) = geometry.get("coordinates") {
        visit_coords(coords, f);
    }
}

fn visit_coords(value: &Value, f: &mut impl FnMut(f64, f64)) {
    let Some(items) = value.as_array() else {
        return;
    };
    if let (Some(x), Some(y)) = (
        items.first().and_then(Value::as_f64),
        items.get(1).and_then(Value::as_f64),
    ) {
        if x.is_finite() && y.is_finite() {
            f(x, y);
        }
        return;
    }
    for item in items {
        visit_coords(item, f);
    }
}

/// Summary of an uploaded GeoJSON file.
#[derive(Debug)]
pub struct GeoJsonSummary {
    pub feature_count: usize,
    pub geometry_type: String,
    pub bbox: Option<Bbox>,
}

/// Validate and summarise a GeoJSON upload. Rejects projected coordinates (e.g. HK1980 Grid,
/// EPSG:2326) because the WFS publishes everything as WGS84 longitude/latitude.
pub fn summarize_geojson(bytes: &[u8]) -> AppResult<GeoJsonSummary> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|e| AppError::bad_request(format!("invalid GeoJSON: {e}")))?;
    if let Some(name) = value
        .get("crs")
        .and_then(|crs| crs.get("properties"))
        .and_then(|props| props.get("name"))
        .and_then(Value::as_str)
    {
        let lower = name.to_ascii_lowercase();
        let wgs84 = lower.contains("crs84") || lower.ends_with(":4326") || lower.ends_with("/4326");
        if !wgs84 {
            return Err(AppError::bad_request(format!(
                "GeoJSON CRS {name} is not supported; reproject to WGS84 (EPSG:4326) first"
            )));
        }
    }
    let features: Vec<&Value> = match value.get("type").and_then(Value::as_str) {
        Some("FeatureCollection") => value
            .get("features")
            .and_then(Value::as_array)
            .map(|f| f.iter().collect())
            .ok_or_else(|| AppError::bad_request("FeatureCollection has no features array"))?,
        Some("Feature") => vec![&value],
        _ => {
            return Err(AppError::bad_request(
                "GeoJSON must be a FeatureCollection or Feature",
            ));
        }
    };
    let mut types: BTreeMap<String, usize> = BTreeMap::new();
    let mut bbox: Option<Bbox> = None;
    let mut projected = false;
    for feature in &features {
        let Some(geometry) = feature.get("geometry").filter(|g| !g.is_null()) else {
            continue;
        };
        let kind = geometry
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("Unknown");
        *types.entry(kind.to_owned()).or_default() += 1;
        visit_positions(geometry, &mut |x, y| {
            if !(-180.0..=180.0).contains(&x) || !(-90.0..=90.0).contains(&y) {
                projected = true;
            }
            bbox = Some(match bbox {
                None => [x, y, x, y],
                Some([a, b, c, d]) => [a.min(x), b.min(y), c.max(x), d.max(y)],
            });
        });
    }
    if projected {
        return Err(AppError::bad_request(
            "coordinates are outside longitude/latitude range; the file looks projected (e.g. EPSG:2326 HK1980 Grid). Reproject to EPSG:4326 first",
        ));
    }
    let geometry_type = match types.len() {
        0 => "No geometry".to_owned(),
        1 => types.into_keys().next().unwrap_or_default(),
        _ => {
            let mut families: Vec<&str> = types
                .keys()
                .map(|t| t.strip_prefix("Multi").unwrap_or(t))
                .collect();
            families.sort_unstable();
            families.dedup();
            if families.len() == 1 {
                format!("Multi{}", families[0])
            } else {
                "Mixed".to_owned()
            }
        }
    };
    Ok(GeoJsonSummary {
        feature_count: features.len(),
        geometry_type,
        bbox,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{"type":"FeatureCollection","features":[
        {"type":"Feature","id":1,"properties":{"name":"Central"},"geometry":{"type":"Point","coordinates":[114.158,22.282]}},
        {"type":"Feature","properties":{"name":"Tsim Sha Tsui"},"geometry":{"type":"Point","coordinates":[114.172,22.297]}},
        {"type":"Feature","properties":{"name":"Line"},"geometry":{"type":"LineString","coordinates":[[113.9,22.2],[114.0,22.3]]}},
        {"type":"Feature","properties":{"name":"No geometry"},"geometry":null}
    ]}"#;

    #[test]
    fn bbox_queries_use_envelopes_and_keep_file_order() {
        let index = LayerIndex::from_slice(SAMPLE.as_bytes()).unwrap();
        assert_eq!(index.len(), 4);
        assert_eq!(index.query(None), vec![0, 1, 2, 3]);
        assert_eq!(index.query(Some([114.1, 22.25, 114.2, 22.3])), vec![0, 1]);
        assert_eq!(index.query(Some([113.95, 22.25, 113.96, 22.26])), vec![2]);
        assert!(index.query(Some([0.0, 0.0, 1.0, 1.0])).is_empty());
    }

    #[test]
    fn summarizes_and_rejects_projected_files() {
        let summary = summarize_geojson(SAMPLE.as_bytes()).unwrap();
        assert_eq!(summary.feature_count, 4);
        assert_eq!(summary.geometry_type, "Mixed");
        assert_eq!(summary.bbox, Some([113.9, 22.2, 114.172, 22.3]));

        let hk1980 = r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[836000,818000]}}]}"#;
        assert!(summarize_geojson(hk1980.as_bytes()).is_err());
        let declared = r#"{"type":"FeatureCollection","crs":{"type":"name","properties":{"name":"urn:ogc:def:crs:EPSG::2326"}},"features":[]}"#;
        assert!(summarize_geojson(declared.as_bytes()).is_err());

        let multi = r#"{"type":"FeatureCollection","features":[
          {"type":"Feature","properties":{},"geometry":{"type":"Polygon","coordinates":[[[114,22],[114.1,22],[114.1,22.1],[114,22]]]}},
          {"type":"Feature","properties":{},"geometry":{"type":"MultiPolygon","coordinates":[[[[114,22],[114.1,22],[114.1,22.1],[114,22]]]]}}]}"#;
        assert_eq!(
            summarize_geojson(multi.as_bytes()).unwrap().geometry_type,
            "MultiPolygon"
        );
    }
}

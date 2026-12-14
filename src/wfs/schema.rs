//! Feature-type schema inferred from GeoJSON properties, used for DescribeFeatureType and GML.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::{Map, Value, value::RawValue};

pub const GEOMETRY_ELEMENT: &str = "geometry";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldType {
    Boolean,
    Integer,
    Double,
    String,
}

impl FieldType {
    pub fn xsd(self) -> &'static str {
        match self {
            Self::Boolean => "xsd:boolean",
            Self::Integer => "xsd:long",
            Self::Double => "xsd:double",
            Self::String => "xsd:string",
        }
    }

    fn of(value: &Value) -> Option<Self> {
        match value {
            Value::Null => None,
            Value::Bool(_) => Some(Self::Boolean),
            Value::Number(n) if n.is_i64() || n.is_u64() => Some(Self::Integer),
            Value::Number(_) => Some(Self::Double),
            _ => Some(Self::String),
        }
    }

    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (a, b) if a == b => a,
            (Self::Integer, Self::Double) | (Self::Double, Self::Integer) => Self::Double,
            _ => Self::String,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SchemaField {
    /// Property key as it appears in the GeoJSON.
    pub key: String,
    /// XML element name (an NCName, unique within the type).
    pub element: String,
    pub field_type: FieldType,
}

#[derive(Clone, Debug, Default)]
pub struct LayerSchema {
    pub fields: Vec<SchemaField>,
    by_key: HashMap<String, usize>,
}

#[derive(Deserialize)]
struct PropertiesOnly {
    #[serde(default)]
    properties: Option<Map<String, Value>>,
}

impl LayerSchema {
    /// Union of property keys across all features, in first-seen order, with merged types.
    pub fn infer(features: &[Box<RawValue>]) -> Self {
        let mut order: Vec<String> = Vec::new();
        let mut types: HashMap<String, Option<FieldType>> = HashMap::new();
        for raw in features {
            let Ok(parsed) = serde_json::from_str::<PropertiesOnly>(raw.get()) else {
                continue;
            };
            for (key, value) in parsed.properties.unwrap_or_default() {
                let observed = FieldType::of(&value);
                match types.get_mut(&key) {
                    Some(slot) => {
                        *slot = match (*slot, observed) {
                            (Some(a), Some(b)) => Some(a.merge(b)),
                            (a, b) => a.or(b),
                        }
                    }
                    None => {
                        order.push(key.clone());
                        types.insert(key, observed);
                    }
                }
            }
        }
        let mut used: HashSet<String> = HashSet::from([GEOMETRY_ELEMENT.to_owned()]);
        let mut fields = Vec::with_capacity(order.len());
        let mut by_key = HashMap::with_capacity(order.len());
        for key in order {
            let base = ncname(&key);
            let mut element = base.clone();
            let mut n = 2;
            while used.contains(&element) {
                element = format!("{base}_{n}");
                n += 1;
            }
            used.insert(element.clone());
            by_key.insert(key.clone(), fields.len());
            fields.push(SchemaField {
                field_type: types
                    .get(&key)
                    .copied()
                    .flatten()
                    .unwrap_or(FieldType::String),
                key,
                element,
            });
        }
        Self { fields, by_key }
    }

    pub fn field(&self, key: &str) -> Option<&SchemaField> {
        self.by_key.get(key).map(|&i| &self.fields[i])
    }

    /// Resolve a requested property name (original key or element name, optionally prefixed).
    pub fn resolve(&self, name: &str) -> Option<&SchemaField> {
        let name = name.rsplit(':').next().unwrap_or(name);
        self.field(name)
            .or_else(|| self.fields.iter().find(|f| f.element == name))
    }
}

/// Make an XML NCName from an arbitrary property key (Unicode letters are kept).
pub fn ncname(key: &str) -> String {
    let mut out: String = key
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if !out
        .chars()
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '_')
    {
        out.insert(0, '_');
    }
    out
}

/// GML property type for a layer geometry type.
pub fn geometry_property_type(geometry_type: &str) -> &'static str {
    match geometry_type {
        "Point" => "gml:PointPropertyType",
        "LineString" => "gml:CurvePropertyType",
        "Polygon" => "gml:SurfacePropertyType",
        "MultiPoint" => "gml:MultiPointPropertyType",
        "MultiLineString" => "gml:MultiCurvePropertyType",
        "MultiPolygon" => "gml:MultiSurfacePropertyType",
        _ => "gml:GeometryPropertyType",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_types_and_unique_element_names() {
        let features: Vec<Box<RawValue>> = [
            r#"{"type":"Feature","properties":{"name":"A","count":1,"area":1,"geometry":"x","名稱":"中環","2nd":true},"geometry":null}"#,
            r#"{"type":"Feature","properties":{"name":"B","count":2,"area":2.5,"extra":null,"mixed":1},"geometry":null}"#,
            r#"{"type":"Feature","properties":{"mixed":"text","a b":{"nested":1}},"geometry":null}"#,
        ]
        .iter()
        .map(|s| RawValue::from_string((*s).to_owned()).unwrap())
        .collect();
        let schema = LayerSchema::infer(&features);
        let summary: Vec<(&str, &str, &str)> = schema
            .fields
            .iter()
            .map(|f| (f.key.as_str(), f.element.as_str(), f.field_type.xsd()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("name", "name", "xsd:string"),
                ("count", "count", "xsd:long"),
                ("area", "area", "xsd:double"),
                ("geometry", "geometry_2", "xsd:string"),
                ("名稱", "名稱", "xsd:string"),
                ("2nd", "_2nd", "xsd:boolean"),
                ("extra", "extra", "xsd:string"),
                ("mixed", "mixed", "xsd:string"),
                ("a b", "a_b", "xsd:string"),
            ]
        );
        assert_eq!(schema.resolve("hkgeotiles:a_b").unwrap().key, "a b");
    }
}

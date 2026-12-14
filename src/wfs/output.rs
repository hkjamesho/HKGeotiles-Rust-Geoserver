//! WFS response documents: capabilities, schemas, stored queries and feature collections.

use std::{collections::HashSet, fmt::Write as _};

use serde::Deserialize;
use serde_json::{Map, Value};

use super::{
    LoadedLayer, WfsLayer,
    request::{GET_FEATURE_BY_ID, WfsVersion},
    schema::{GEOMETRY_ELEMENT, LayerSchema, geometry_property_type},
};
use crate::{
    ogc::{CrsKind, OwsError, classify_crs},
    util::xml_escape,
};

pub const DEFAULT_SRS: &str = "urn:ogc:def:crs:EPSG::4326";
const GML32_NS: &str = "http://www.opengis.net/gml/3.2";
const GML311_NS: &str = "http://www.opengis.net/gml";

/// Namespace and endpoint information shared by all documents.
pub struct Ctx<'a> {
    pub prefix: &'a str,
    pub ns_uri: &'a str,
    /// Absolute URL of the WFS endpoint (`…/api/wfs`).
    pub endpoint: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GmlVersion {
    V32,
    V311,
}

impl GmlVersion {
    pub fn for_wfs(version: WfsVersion) -> Self {
        match version {
            WfsVersion::V200 => Self::V32,
            WfsVersion::V110 => Self::V311,
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::V32 => "application/gml+xml; version=3.2",
            Self::V311 => "text/xml; subtype=gml/3.1.1",
        }
    }

    fn ns(self) -> &'static str {
        match self {
            Self::V32 => GML32_NS,
            Self::V311 => GML311_NS,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    GeoJson(&'static str),
    Gml(GmlVersion),
}

impl Format {
    pub fn content_type(self) -> &'static str {
        match self {
            Self::GeoJson(content_type) => content_type,
            Self::Gml(gml) => gml.content_type(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::GeoJson(_) => "application/json",
            Self::Gml(GmlVersion::V32) => "gml32",
            Self::Gml(GmlVersion::V311) => "gml311",
        }
    }
}

fn normalize_format(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '+' | '"' | '\''))
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Resolve the GetFeature output format. Without `outputFormat`, OGC clients (which always send
/// VERSION) get the version's GML; ad-hoc callers get GeoJSON, as the original server returned.
pub fn resolve_format(
    raw: Option<&str>,
    version: WfsVersion,
    version_explicit: bool,
) -> Result<Format, OwsError> {
    let default_gml = GmlVersion::for_wfs(version);
    let Some(raw) = raw else {
        return Ok(if version_explicit {
            Format::Gml(default_gml)
        } else {
            Format::GeoJson("application/json; charset=utf-8")
        });
    };
    let format = match normalize_format(raw).as_str() {
        "application/json" | "json" | "geojson" | "application/json;subtype=geojson" => {
            Format::GeoJson("application/json; charset=utf-8")
        }
        "application/geojson" | "application/vnd.geojson" => {
            Format::GeoJson("application/geo+json")
        }
        "application/gmlxml;version=3.2"
        | "application/gmlxml;version=3.2.1"
        | "text/xml;subtype=gml/3.2"
        | "text/xml;subtype=gml/3.2.1"
        | "gml32"
        | "gml3.2" => Format::Gml(GmlVersion::V32),
        "text/xml;subtype=gml/3.1.1" | "application/gmlxml;version=3.1" | "gml3" | "gml311" => {
            Format::Gml(GmlVersion::V311)
        }
        "text/xml" | "application/xml" | "xml" | "application/gmlxml" => Format::Gml(default_gml),
        _ => {
            return Err(OwsError::invalid(
                "outputFormat",
                format!(
                    "unsupported outputFormat {raw}; use application/json, application/gml+xml; version=3.2 or text/xml; subtype=gml/3.1.1"
                ),
            ));
        }
    };
    Ok(format)
}

/// GML version of a DescribeFeatureType schema (`outputFormat` may pick the other one).
pub fn schema_gml_version(raw: Option<&str>, version: WfsVersion) -> GmlVersion {
    match raw.map(normalize_format) {
        Some(f) if f.contains("3.1") || f == "gml3" => GmlVersion::V311,
        Some(f) if f.contains("3.2") => GmlVersion::V32,
        _ => GmlVersion::for_wfs(version),
    }
}

/// Output CRS name and axis order.
pub struct SrsOut {
    pub name: String,
    pub lat_lon: bool,
}

pub fn resolve_srs(raw: Option<&str>) -> Result<SrsOut, OwsError> {
    let Some(raw) = raw else {
        return Ok(SrsOut {
            name: DEFAULT_SRS.to_owned(),
            lat_lon: true,
        });
    };
    match classify_crs(raw) {
        CrsKind::LonLat => Ok(SrsOut {
            name: raw.to_owned(),
            lat_lon: false,
        }),
        CrsKind::LatLon => Ok(SrsOut {
            name: raw.to_owned(),
            lat_lon: true,
        }),
        _ => Err(OwsError::invalid(
            "srsName",
            format!("unsupported srsName {raw}; features are published in EPSG:4326"),
        )),
    }
}

fn layer_title(layer: &WfsLayer) -> String {
    match (layer.title_en.is_empty(), layer.title_zh.is_empty()) {
        (false, false) => format!("{} / {}", layer.title_en, layer.title_zh),
        (false, true) => layer.title_en.clone(),
        (true, false) => layer.title_zh.clone(),
        (true, true) => layer.type_name.clone(),
    }
}

const GETFEATURE_FORMATS_V2: &[&str] = &[
    "application/gml+xml; version=3.2",
    "text/xml; subtype=gml/3.1.1",
    "application/json",
    "application/geo+json",
];

pub fn capabilities(
    ctx: &Ctx<'_>,
    version: WfsVersion,
    title: &str,
    abstract_: &str,
    layers: &[WfsLayer],
    max_features: usize,
) -> String {
    match version {
        WfsVersion::V200 => capabilities_v2(ctx, title, abstract_, layers, max_features),
        WfsVersion::V110 => capabilities_v11(ctx, title, abstract_, layers),
    }
}

fn capabilities_v2(
    ctx: &Ctx<'_>,
    title: &str,
    abstract_: &str,
    layers: &[WfsLayer],
    max_features: usize,
) -> String {
    let endpoint = xml_escape(ctx.endpoint);
    let prefix = ctx.prefix;
    let mut xml = String::with_capacity(8192 + layers.len() * 1024);
    let _ = write!(
        xml,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<wfs:WFS_Capabilities version="2.0.0" xmlns:wfs="http://www.opengis.net/wfs/2.0" xmlns:ows="http://www.opengis.net/ows/1.1" xmlns:fes="http://www.opengis.net/fes/2.0" xmlns:gml="http://www.opengis.net/gml/3.2" xmlns:xlink="http://www.w3.org/1999/xlink" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:{prefix}="{ns}" xsi:schemaLocation="http://www.opengis.net/wfs/2.0 http://schemas.opengis.net/wfs/2.0/wfs.xsd">
  <ows:ServiceIdentification>
    <ows:Title>{title}</ows:Title>
    <ows:Abstract>{abstract_}</ows:Abstract>
    <ows:ServiceType>WFS</ows:ServiceType>
    <ows:ServiceTypeVersion>2.0.0</ows:ServiceTypeVersion>
    <ows:ServiceTypeVersion>1.1.0</ows:ServiceTypeVersion>
    <ows:Fees>NONE</ows:Fees>
    <ows:AccessConstraints>NONE</ows:AccessConstraints>
  </ows:ServiceIdentification>
  <ows:ServiceProvider><ows:ProviderName>{title}</ows:ProviderName><ows:ServiceContact/></ows:ServiceProvider>
  <ows:OperationsMetadata>
"#,
        ns = xml_escape(ctx.ns_uri),
        title = xml_escape(title),
        abstract_ = xml_escape(abstract_),
    );
    let dcp = format!(
        r#"<ows:DCP><ows:HTTP><ows:Get xlink:href="{endpoint}?"/><ows:Post xlink:href="{endpoint}"/></ows:HTTP></ows:DCP>"#
    );
    let _ = writeln!(
        xml,
        r#"    <ows:Operation name="GetCapabilities">{dcp}<ows:Parameter name="AcceptVersions"><ows:AllowedValues><ows:Value>2.0.0</ows:Value><ows:Value>1.1.0</ows:Value></ows:AllowedValues></ows:Parameter><ows:Parameter name="AcceptFormats"><ows:AllowedValues><ows:Value>text/xml</ows:Value></ows:AllowedValues></ows:Parameter></ows:Operation>"#
    );
    let _ = writeln!(
        xml,
        r#"    <ows:Operation name="DescribeFeatureType">{dcp}<ows:Parameter name="outputFormat"><ows:AllowedValues><ows:Value>application/gml+xml; version=3.2</ows:Value><ows:Value>text/xml; subtype=gml/3.1.1</ows:Value></ows:AllowedValues></ows:Parameter></ows:Operation>"#
    );
    let formats: String = GETFEATURE_FORMATS_V2
        .iter()
        .map(|f| format!("<ows:Value>{}</ows:Value>", xml_escape(f)))
        .collect();
    let _ = writeln!(
        xml,
        r#"    <ows:Operation name="GetFeature">{dcp}<ows:Parameter name="outputFormat"><ows:AllowedValues>{formats}</ows:AllowedValues></ows:Parameter><ows:Parameter name="resultType"><ows:AllowedValues><ows:Value>results</ows:Value><ows:Value>hits</ows:Value></ows:AllowedValues></ows:Parameter></ows:Operation>"#
    );
    let _ = writeln!(
        xml,
        r#"    <ows:Operation name="ListStoredQueries">{dcp}</ows:Operation>"#
    );
    let _ = writeln!(
        xml,
        r#"    <ows:Operation name="DescribeStoredQueries">{dcp}</ows:Operation>"#
    );
    let _ = writeln!(
        xml,
        r#"    <ows:Parameter name="version"><ows:AllowedValues><ows:Value>2.0.0</ows:Value><ows:Value>1.1.0</ows:Value></ows:AllowedValues></ows:Parameter>"#
    );
    for (name, value) in [
        ("ImplementsBasicWFS", true),
        ("ImplementsTransactionalWFS", false),
        ("ImplementsLockingWFS", false),
        ("KVPEncoding", true),
        ("XMLEncoding", true),
        ("SOAPEncoding", false),
        ("ImplementsInheritance", false),
        ("ImplementsRemoteResolve", false),
        ("ImplementsResultPaging", true),
        ("ImplementsStandardJoins", false),
        ("ImplementsSpatialJoins", false),
        ("ImplementsTemporalJoins", false),
        ("ImplementsFeatureVersioning", false),
        ("ManageStoredQueries", false),
    ] {
        let _ = writeln!(
            xml,
            r#"    <ows:Constraint name="{name}"><ows:NoValues/><ows:DefaultValue>{}</ows:DefaultValue></ows:Constraint>"#,
            if value { "TRUE" } else { "FALSE" }
        );
    }
    if max_features > 0 {
        let _ = writeln!(
            xml,
            r#"    <ows:Constraint name="CountDefault"><ows:NoValues/><ows:DefaultValue>{max_features}</ows:DefaultValue></ows:Constraint>"#
        );
    }
    xml.push_str("  </ows:OperationsMetadata>\n  <wfs:FeatureTypeList>\n");
    for layer in layers {
        let [minx, miny, maxx, maxy] = layer.bbox();
        let keywords = if layer.category.is_empty() {
            String::new()
        } else {
            format!(
                "<ows:Keywords><ows:Keyword>{}</ows:Keyword></ows:Keywords>",
                xml_escape(&layer.category)
            )
        };
        let _ = writeln!(
            xml,
            r#"    <wfs:FeatureType><wfs:Name>{prefix}:{name}</wfs:Name><wfs:Title>{title}</wfs:Title><wfs:Abstract>{abstract_}</wfs:Abstract>{keywords}<wfs:DefaultCRS>{DEFAULT_SRS}</wfs:DefaultCRS><wfs:OtherCRS>urn:ogc:def:crs:OGC:1.3:CRS84</wfs:OtherCRS><ows:WGS84BoundingBox><ows:LowerCorner>{minx} {miny}</ows:LowerCorner><ows:UpperCorner>{maxx} {maxy}</ows:UpperCorner></ows:WGS84BoundingBox></wfs:FeatureType>"#,
            name = xml_escape(&layer.type_name),
            title = xml_escape(&layer_title(layer)),
            abstract_ = xml_escape(&layer.abstract_),
        );
    }
    xml.push_str("  </wfs:FeatureTypeList>\n  <fes:Filter_Capabilities>\n    <fes:Conformance>\n");
    for (name, value) in [
        ("ImplementsQuery", true),
        ("ImplementsAdHocQuery", true),
        ("ImplementsFunctions", false),
        ("ImplementsResourceId", true),
        ("ImplementsMinStandardFilter", false),
        ("ImplementsStandardFilter", false),
        ("ImplementsMinSpatialFilter", true),
        ("ImplementsSpatialFilter", false),
        ("ImplementsMinTemporalFilter", false),
        ("ImplementsTemporalFilter", false),
        ("ImplementsVersionNav", false),
        ("ImplementsSorting", false),
        ("ImplementsExtendedOperators", false),
        ("ImplementsMinimumXPath", false),
        ("ImplementsSchemaElementFunc", false),
    ] {
        let _ = writeln!(
            xml,
            r#"      <fes:Constraint name="{name}"><ows:NoValues/><ows:DefaultValue>{}</ows:DefaultValue></fes:Constraint>"#,
            if value { "TRUE" } else { "FALSE" }
        );
    }
    xml.push_str(
        r#"    </fes:Conformance>
    <fes:Id_Capabilities><fes:ResourceIdentifier name="fes:ResourceId"/></fes:Id_Capabilities>
    <fes:Spatial_Capabilities><fes:GeometryOperands><fes:GeometryOperand name="gml:Envelope"/></fes:GeometryOperands><fes:SpatialOperators><fes:SpatialOperator name="BBOX"/></fes:SpatialOperators></fes:Spatial_Capabilities>
  </fes:Filter_Capabilities>
</wfs:WFS_Capabilities>
"#,
    );
    xml
}

fn capabilities_v11(ctx: &Ctx<'_>, title: &str, abstract_: &str, layers: &[WfsLayer]) -> String {
    let endpoint = xml_escape(ctx.endpoint);
    let prefix = ctx.prefix;
    let mut xml = String::with_capacity(4096 + layers.len() * 1024);
    let _ = write!(
        xml,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<wfs:WFS_Capabilities version="1.1.0" xmlns:wfs="http://www.opengis.net/wfs" xmlns:ows="http://www.opengis.net/ows" xmlns:ogc="http://www.opengis.net/ogc" xmlns:gml="http://www.opengis.net/gml" xmlns:xlink="http://www.w3.org/1999/xlink" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:{prefix}="{ns}" xsi:schemaLocation="http://www.opengis.net/wfs http://schemas.opengis.net/wfs/1.1.0/wfs.xsd">
  <ows:ServiceIdentification>
    <ows:Title>{title}</ows:Title>
    <ows:Abstract>{abstract_}</ows:Abstract>
    <ows:ServiceType>WFS</ows:ServiceType>
    <ows:ServiceTypeVersion>1.1.0</ows:ServiceTypeVersion>
    <ows:Fees>NONE</ows:Fees>
    <ows:AccessConstraints>NONE</ows:AccessConstraints>
  </ows:ServiceIdentification>
  <ows:ServiceProvider><ows:ProviderName>{title}</ows:ProviderName></ows:ServiceProvider>
  <ows:OperationsMetadata>
"#,
        ns = xml_escape(ctx.ns_uri),
        title = xml_escape(title),
        abstract_ = xml_escape(abstract_),
    );
    let dcp = format!(
        r#"<ows:DCP><ows:HTTP><ows:Get xlink:href="{endpoint}?"/><ows:Post xlink:href="{endpoint}"/></ows:HTTP></ows:DCP>"#
    );
    let _ = writeln!(
        xml,
        r#"    <ows:Operation name="GetCapabilities">{dcp}<ows:Parameter name="AcceptVersions"><ows:Value>1.1.0</ows:Value><ows:Value>2.0.0</ows:Value></ows:Parameter></ows:Operation>"#
    );
    let _ = writeln!(
        xml,
        r#"    <ows:Operation name="DescribeFeatureType">{dcp}<ows:Parameter name="outputFormat"><ows:Value>text/xml; subtype=gml/3.1.1</ows:Value></ows:Parameter></ows:Operation>"#
    );
    let _ = writeln!(
        xml,
        r#"    <ows:Operation name="GetFeature">{dcp}<ows:Parameter name="resultType"><ows:Value>results</ows:Value><ows:Value>hits</ows:Value></ows:Parameter><ows:Parameter name="outputFormat"><ows:Value>text/xml; subtype=gml/3.1.1</ows:Value><ows:Value>application/json</ows:Value></ows:Parameter></ows:Operation>"#
    );
    xml.push_str("  </ows:OperationsMetadata>\n  <wfs:FeatureTypeList>\n    <wfs:Operations><wfs:Operation>Query</wfs:Operation></wfs:Operations>\n");
    for layer in layers {
        let [minx, miny, maxx, maxy] = layer.bbox();
        let _ = writeln!(
            xml,
            r#"    <wfs:FeatureType><wfs:Name>{prefix}:{name}</wfs:Name><wfs:Title>{title}</wfs:Title><wfs:Abstract>{abstract_}</wfs:Abstract><wfs:DefaultSRS>{DEFAULT_SRS}</wfs:DefaultSRS><wfs:OutputFormats><wfs:Format>text/xml; subtype=gml/3.1.1</wfs:Format><wfs:Format>application/json</wfs:Format></wfs:OutputFormats><ows:WGS84BoundingBox><ows:LowerCorner>{minx} {miny}</ows:LowerCorner><ows:UpperCorner>{maxx} {maxy}</ows:UpperCorner></ows:WGS84BoundingBox></wfs:FeatureType>"#,
            name = xml_escape(&layer.type_name),
            title = xml_escape(&layer_title(layer)),
            abstract_ = xml_escape(&layer.abstract_),
        );
    }
    xml.push_str(
        r#"  </wfs:FeatureTypeList>
  <ogc:Filter_Capabilities>
    <ogc:Spatial_Capabilities><ogc:GeometryOperands><ogc:GeometryOperand>gml:Envelope</ogc:GeometryOperand></ogc:GeometryOperands><ogc:SpatialOperators><ogc:SpatialOperator name="BBOX"/></ogc:SpatialOperators></ogc:Spatial_Capabilities>
    <ogc:Scalar_Capabilities/>
    <ogc:Id_Capabilities><ogc:FID/></ogc:Id_Capabilities>
  </ogc:Filter_Capabilities>
</wfs:WFS_Capabilities>
"#,
    );
    xml
}

/// XML Schema for the requested feature types.
pub fn describe_feature_type(
    ctx: &Ctx<'_>,
    gml: GmlVersion,
    layers: &[(&WfsLayer, &LayerSchema)],
) -> String {
    let (gml_location, substitution) = match gml {
        GmlVersion::V32 => (
            "http://schemas.opengis.net/gml/3.2.1/gml.xsd",
            "gml:AbstractFeature",
        ),
        GmlVersion::V311 => (
            "http://schemas.opengis.net/gml/3.1.1/base/gml.xsd",
            "gml:_Feature",
        ),
    };
    let prefix = ctx.prefix;
    let ns = xml_escape(ctx.ns_uri);
    let mut xml = String::with_capacity(2048);
    let _ = writeln!(
        xml,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<xsd:schema xmlns:xsd="http://www.w3.org/2001/XMLSchema" xmlns:gml="{gml_ns}" xmlns:{prefix}="{ns}" targetNamespace="{ns}" elementFormDefault="qualified" version="1.0">
  <xsd:import namespace="{gml_ns}" schemaLocation="{gml_location}"/>"#,
        gml_ns = gml.ns(),
    );
    for (layer, schema) in layers {
        let name = xml_escape(&layer.type_name);
        let _ = writeln!(
            xml,
            r#"  <xsd:complexType name="{name}Type">
    <xsd:complexContent>
      <xsd:extension base="gml:AbstractFeatureType">
        <xsd:sequence>
          <xsd:element name="{GEOMETRY_ELEMENT}" type="{}" minOccurs="0" maxOccurs="1" nillable="true"/>"#,
            geometry_property_type(&layer.geometry_type)
        );
        for field in &schema.fields {
            let _ = writeln!(
                xml,
                r#"          <xsd:element name="{}" type="{}" minOccurs="0" maxOccurs="1" nillable="true"/>"#,
                xml_escape(&field.element),
                field.field_type.xsd()
            );
        }
        let _ = writeln!(
            xml,
            r#"        </xsd:sequence>
      </xsd:extension>
    </xsd:complexContent>
  </xsd:complexType>
  <xsd:element name="{name}" type="{prefix}:{name}Type" substitutionGroup="{substitution}"/>"#
        );
    }
    xml.push_str("</xsd:schema>\n");
    xml
}

pub fn list_stored_queries(ctx: &Ctx<'_>, layers: &[WfsLayer]) -> String {
    let mut xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<wfs:ListStoredQueriesResponse xmlns:wfs="http://www.opengis.net/wfs/2.0" xmlns:{}="{}">
  <wfs:StoredQuery id="{GET_FEATURE_BY_ID}">
    <wfs:Title>Get feature by identifier</wfs:Title>
"#,
        ctx.prefix,
        xml_escape(ctx.ns_uri)
    );
    for layer in layers {
        let _ = writeln!(
            xml,
            "    <wfs:ReturnFeatureType>{}:{}</wfs:ReturnFeatureType>",
            ctx.prefix,
            xml_escape(&layer.type_name)
        );
    }
    xml.push_str("  </wfs:StoredQuery>\n</wfs:ListStoredQueriesResponse>\n");
    xml
}

pub fn describe_stored_queries() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<wfs:DescribeStoredQueriesResponse xmlns:wfs="http://www.opengis.net/wfs/2.0" xmlns:xsd="http://www.w3.org/2001/XMLSchema">
  <wfs:StoredQueryDescription id="{GET_FEATURE_BY_ID}">
    <wfs:Title>Get feature by identifier</wfs:Title>
    <wfs:Abstract>Returns the single feature whose identifier is ID (typeName.N).</wfs:Abstract>
    <wfs:Parameter name="ID" type="xsd:string"/>
    <wfs:QueryExpressionText isPrivate="true" language="urn:ogc:def:queryLanguage:OGC-WFS::WFSQueryExpression" returnFeatureTypes=""/>
  </wfs:StoredQueryDescription>
</wfs:DescribeStoredQueriesResponse>
"#
    )
}

/// One selected feature: `(layer position, feature index within the layer)`.
pub type Selection = (usize, usize);

/// Per-layer projection of properties (`None` = all properties, geometry included).
#[derive(Clone, Debug, Default)]
pub struct Projection {
    pub keys: HashSet<String>,
    pub geometry: bool,
}

#[derive(Deserialize)]
struct FeatureParts {
    #[serde(default)]
    geometry: Option<Value>,
    #[serde(default)]
    properties: Option<Map<String, Value>>,
}

fn project_geojson(raw: &str, projection: &Projection) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(raw) else {
        return raw.to_owned();
    };
    if let Some(props) = value.get_mut("properties").and_then(Value::as_object_mut) {
        props.retain(|key, _| projection.keys.contains(key));
    }
    serde_json::to_string(&value).unwrap_or_else(|_| raw.to_owned())
}

pub fn geojson_collection(
    layers: &[LoadedLayer],
    selected: &[Selection],
    matched: usize,
    projections: &[Option<Projection>],
    timestamp: &str,
) -> String {
    let mut out = String::with_capacity(256 + selected.len() * 256);
    let _ = write!(
        out,
        r#"{{"type":"FeatureCollection","numberMatched":{matched},"numberReturned":{},"timeStamp":"{timestamp}","features":["#,
        selected.len()
    );
    for (i, &(layer, feature)) in selected.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let raw = layers[layer].index.features[feature].get();
        match projections.get(layer).and_then(Option::as_ref) {
            Some(projection) => out.push_str(&project_geojson(raw, projection)),
            None => out.push_str(raw),
        }
    }
    out.push_str("]}");
    out
}

pub fn geojson_feature(
    layer: &LoadedLayer,
    feature: usize,
    projection: Option<&Projection>,
) -> String {
    let raw = layer.index.features[feature].get();
    match projection {
        Some(projection) => project_geojson(raw, projection),
        None => raw.to_owned(),
    }
}

/// Feature collection (or, with `bare`, the single feature) encoded as GML.
#[allow(clippy::too_many_arguments)]
pub fn gml_collection(
    ctx: &Ctx<'_>,
    gml: GmlVersion,
    layers: &[LoadedLayer],
    schemas: &[std::sync::Arc<LayerSchema>],
    selected: &[Selection],
    matched: usize,
    hits_only: bool,
    srs: &SrsOut,
    projections: &[Option<Projection>],
    timestamp: &str,
    bare: bool,
) -> String {
    let prefix = ctx.prefix;
    let ns = xml_escape(ctx.ns_uri);
    let type_list: Vec<String> = layers
        .iter()
        .map(|l| format!("{prefix}:{}", l.meta.type_name))
        .collect();
    let (wfs_version, wfs_ns, wfs_xsd) = match gml {
        GmlVersion::V32 => (
            "2.0.0",
            "http://www.opengis.net/wfs/2.0",
            "http://schemas.opengis.net/wfs/2.0/wfs.xsd",
        ),
        GmlVersion::V311 => (
            "1.1.0",
            "http://www.opengis.net/wfs",
            "http://schemas.opengis.net/wfs/1.1.0/wfs.xsd",
        ),
    };
    let describe = xml_escape(&format!(
        "{}?SERVICE=WFS&VERSION={wfs_version}&REQUEST=DescribeFeatureType&TYPENAMES={}",
        ctx.endpoint,
        type_list.join(",")
    ));
    let namespaces = format!(
        r#"xmlns:wfs="{wfs_ns}" xmlns:gml="{}" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:{prefix}="{ns}""#,
        gml.ns()
    );
    let mut out = String::with_capacity(512 + selected.len() * 512);
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    if bare {
        if let Some(&(layer, feature)) = selected.first() {
            let element = feature_element(
                ctx,
                gml,
                &layers[layer],
                &schemas[layer],
                feature,
                srs,
                projections.get(layer).and_then(Option::as_ref),
                Some(&namespaces),
            );
            out.push_str(&element);
        }
        return out;
    }
    let returned = if hits_only { 0 } else { selected.len() };
    let counts = match gml {
        GmlVersion::V32 => format!(r#"numberMatched="{matched}" numberReturned="{returned}""#),
        GmlVersion::V311 => format!(
            r#"numberOfFeatures="{}""#,
            if hits_only { matched } else { returned }
        ),
    };
    let _ = writeln!(
        out,
        r#"<wfs:FeatureCollection {namespaces} {counts} timeStamp="{timestamp}" xsi:schemaLocation="{wfs_ns} {wfs_xsd} {ns} {describe}">"#
    );
    if !hits_only {
        let member = match gml {
            GmlVersion::V32 => "wfs:member",
            GmlVersion::V311 => "gml:featureMember",
        };
        for &(layer, feature) in selected {
            let element = feature_element(
                ctx,
                gml,
                &layers[layer],
                &schemas[layer],
                feature,
                srs,
                projections.get(layer).and_then(Option::as_ref),
                None,
            );
            let _ = writeln!(out, "  <{member}>{element}</{member}>");
        }
    }
    out.push_str("</wfs:FeatureCollection>\n");
    out
}

#[allow(clippy::too_many_arguments)]
fn feature_element(
    ctx: &Ctx<'_>,
    gml: GmlVersion,
    layer: &LoadedLayer,
    schema: &LayerSchema,
    feature: usize,
    srs: &SrsOut,
    projection: Option<&Projection>,
    namespaces: Option<&str>,
) -> String {
    let prefix = ctx.prefix;
    let type_name = xml_escape(&layer.meta.type_name);
    let fid = format!("{type_name}.{}", feature + 1);
    let parts: FeatureParts =
        serde_json::from_str(layer.index.features[feature].get()).unwrap_or(FeatureParts {
            geometry: None,
            properties: None,
        });
    let mut out = String::with_capacity(512);
    let _ = write!(
        out,
        r#"<{prefix}:{type_name} gml:id="{fid}"{}>"#,
        namespaces.map(|ns| format!(" {ns}")).unwrap_or_default()
    );
    let include_geometry = projection.is_none_or(|p| p.geometry);
    if include_geometry && let Some(geometry) = parts.geometry.as_ref().filter(|g| !g.is_null()) {
        let geometry = promote(geometry, &layer.meta.geometry_type);
        let mut writer = GeometryWriter {
            v32: gml == GmlVersion::V32,
            lat_lon: srs.lat_lon,
            id_base: &fid,
            counter: 0,
        };
        if let Some(encoded) = writer.geometry(&geometry, Some(&srs.name)) {
            let _ = write!(
                out,
                "<{prefix}:{GEOMETRY_ELEMENT}>{encoded}</{prefix}:{GEOMETRY_ELEMENT}>"
            );
        }
    }
    if let Some(properties) = parts.properties {
        for field in &schema.fields {
            if projection.is_some_and(|p| !p.keys.contains(&field.key)) {
                continue;
            }
            let Some(value) = properties.get(&field.key) else {
                continue;
            };
            let text = match value {
                Value::Null => continue,
                Value::Bool(b) => b.to_string(),
                Value::Number(n) => n.to_string(),
                Value::String(s) => xml_escape(s),
                other => xml_escape(&other.to_string()),
            };
            let element = &field.element;
            let _ = write!(out, "<{prefix}:{element}>{text}</{prefix}:{element}>");
        }
    }
    let _ = write!(out, "</{prefix}:{type_name}>");
    out
}

/// Wrap single geometries in their multi counterpart when the layer is declared as multi.
fn promote(geometry: &Value, layer_type: &str) -> Value {
    let kind = geometry.get("type").and_then(Value::as_str).unwrap_or("");
    let wrap = matches!(
        (kind, layer_type),
        ("Point", "MultiPoint") | ("LineString", "MultiLineString") | ("Polygon", "MultiPolygon")
    );
    if wrap && let Some(coords) = geometry.get("coordinates") {
        return serde_json::json!({ "type": layer_type, "coordinates": [coords] });
    }
    geometry.clone()
}

struct GeometryWriter<'a> {
    v32: bool,
    lat_lon: bool,
    id_base: &'a str,
    counter: usize,
}

fn position(value: &Value) -> Option<(f64, f64)> {
    let items = value.as_array()?;
    let x = items.first()?.as_f64()?;
    let y = items.get(1)?.as_f64()?;
    (x.is_finite() && y.is_finite()).then_some((x, y))
}

impl GeometryWriter<'_> {
    fn attrs(&mut self, srs: Option<&str>) -> String {
        let mut attrs = String::new();
        if self.v32 {
            self.counter += 1;
            let _ = write!(attrs, r#" gml:id="{}.g{}""#, self.id_base, self.counter);
        }
        if let Some(srs) = srs {
            let _ = write!(attrs, r#" srsName="{}" srsDimension="2""#, xml_escape(srs));
        }
        attrs
    }

    fn pos(&self, (x, y): (f64, f64), out: &mut String) {
        if self.lat_lon {
            let _ = write!(out, "{y} {x}");
        } else {
            let _ = write!(out, "{x} {y}");
        }
    }

    fn pos_list(&self, value: &Value, min: usize) -> Option<String> {
        let points: Vec<(f64, f64)> = value.as_array()?.iter().filter_map(position).collect();
        if points.len() < min {
            return None;
        }
        let mut out = String::with_capacity(points.len() * 24);
        for (i, point) in points.into_iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            self.pos(point, &mut out);
        }
        Some(out)
    }

    fn point(&mut self, coords: &Value, srs: Option<&str>) -> Option<String> {
        let p = position(coords)?;
        let attrs = self.attrs(srs);
        let mut pos = String::new();
        self.pos(p, &mut pos);
        Some(format!(
            "<gml:Point{attrs}><gml:pos>{pos}</gml:pos></gml:Point>"
        ))
    }

    fn line(&mut self, coords: &Value, srs: Option<&str>) -> Option<String> {
        let list = self.pos_list(coords, 2)?;
        let attrs = self.attrs(srs);
        Some(format!(
            "<gml:LineString{attrs}><gml:posList>{list}</gml:posList></gml:LineString>"
        ))
    }

    fn polygon(&mut self, coords: &Value, srs: Option<&str>) -> Option<String> {
        let rings = coords.as_array()?;
        let exterior = self.pos_list(rings.first()?, 4)?;
        let attrs = self.attrs(srs);
        let mut out = format!(
            "<gml:Polygon{attrs}><gml:exterior><gml:LinearRing><gml:posList>{exterior}</gml:posList></gml:LinearRing></gml:exterior>"
        );
        for ring in &rings[1..] {
            if let Some(list) = self.pos_list(ring, 4) {
                let _ = write!(
                    out,
                    "<gml:interior><gml:LinearRing><gml:posList>{list}</gml:posList></gml:LinearRing></gml:interior>"
                );
            }
        }
        out.push_str("</gml:Polygon>");
        Some(out)
    }

    fn multi(
        &mut self,
        coords: &Value,
        srs: Option<&str>,
        (container, member): (&str, &str),
        part: fn(&mut Self, &Value, Option<&str>) -> Option<String>,
    ) -> Option<String> {
        let attrs = self.attrs(srs);
        let members: Vec<String> = coords
            .as_array()?
            .iter()
            .filter_map(|c| part(self, c, None))
            .collect();
        if members.is_empty() {
            return None;
        }
        let mut out = format!("<gml:{container}{attrs}>");
        for m in members {
            let _ = write!(out, "<gml:{member}>{m}</gml:{member}>");
        }
        let _ = write!(out, "</gml:{container}>");
        Some(out)
    }

    fn geometry(&mut self, geometry: &Value, srs: Option<&str>) -> Option<String> {
        let kind = geometry.get("type")?.as_str()?;
        if kind == "GeometryCollection" {
            let attrs = self.attrs(srs);
            let members: Vec<String> = geometry
                .get("geometries")?
                .as_array()?
                .iter()
                .filter_map(|g| self.geometry(g, None))
                .collect();
            if members.is_empty() {
                return None;
            }
            let mut out = format!("<gml:MultiGeometry{attrs}>");
            for m in members {
                let _ = write!(out, "<gml:geometryMember>{m}</gml:geometryMember>");
            }
            out.push_str("</gml:MultiGeometry>");
            return Some(out);
        }
        let coords = geometry.get("coordinates")?;
        match kind {
            "Point" => self.point(coords, srs),
            "LineString" => self.line(coords, srs),
            "Polygon" => self.polygon(coords, srs),
            "MultiPoint" => self.multi(coords, srs, ("MultiPoint", "pointMember"), Self::point),
            "MultiLineString" => self.multi(coords, srs, ("MultiCurve", "curveMember"), Self::line),
            "MultiPolygon" => self.multi(
                coords,
                srs,
                ("MultiSurface", "surfaceMember"),
                Self::polygon,
            ),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn output_format_resolution() {
        let v2 = WfsVersion::V200;
        assert_eq!(
            resolve_format(None, v2, true).unwrap(),
            Format::Gml(GmlVersion::V32)
        );
        assert!(matches!(
            resolve_format(None, v2, false).unwrap(),
            Format::GeoJson(_)
        ));
        assert_eq!(
            resolve_format(None, WfsVersion::V110, true).unwrap(),
            Format::Gml(GmlVersion::V311)
        );
        // '+' decoded as a space by form encoding.
        assert_eq!(
            resolve_format(Some("application/gml xml; version=3.2"), v2, true).unwrap(),
            Format::Gml(GmlVersion::V32)
        );
        assert_eq!(
            resolve_format(Some("application/geo+json"), v2, true).unwrap(),
            Format::GeoJson("application/geo+json")
        );
        assert!(resolve_format(Some("shape-zip"), v2, true).is_err());
    }

    #[test]
    fn gml_geometry_axis_order_and_ids() {
        let mut writer = GeometryWriter {
            v32: true,
            lat_lon: true,
            id_base: "roads.1",
            counter: 0,
        };
        let poly = json!({"type":"MultiPolygon","coordinates":[[[[114.0,22.0],[114.1,22.0],[114.1,22.1],[114.0,22.0]]]]});
        let gml = writer.geometry(&poly, Some(DEFAULT_SRS)).unwrap();
        assert_eq!(
            gml,
            r#"<gml:MultiSurface gml:id="roads.1.g1" srsName="urn:ogc:def:crs:EPSG::4326" srsDimension="2"><gml:surfaceMember><gml:Polygon gml:id="roads.1.g2"><gml:exterior><gml:LinearRing><gml:posList>22 114 22 114.1 22.1 114.1 22 114</gml:posList></gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface>"#
        );
        let mut lon_lat = GeometryWriter {
            v32: false,
            lat_lon: false,
            id_base: "x",
            counter: 0,
        };
        assert_eq!(
            lon_lat
                .geometry(&json!({"type":"Point","coordinates":[114.2,22.3]}), None)
                .unwrap(),
            "<gml:Point><gml:pos>114.2 22.3</gml:pos></gml:Point>"
        );
        assert!(
            lon_lat
                .geometry(&json!({"type":"Polygon","coordinates":[[[1,2]]]}), None)
                .is_none()
        );
        assert_eq!(
            promote(&json!({"type":"Point","coordinates":[1,2]}), "MultiPoint"),
            json!({"type":"MultiPoint","coordinates":[[1,2]]})
        );
    }
}

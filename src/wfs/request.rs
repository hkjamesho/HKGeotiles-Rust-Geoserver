//! Parsing of WFS requests from KVP (GET / form POST) and XML (POST) encodings.

use quick_xml::{Reader, events::Event};

use super::spatial::Bbox;
use crate::{
    ogc::{OwsError, normalize_bbox, parse_bbox_kvp},
    util::KvParams,
};

pub const GET_FEATURE_BY_ID: &str = "urn:ogc:def:query:OGC-WFS::GetFeatureById";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WfsVersion {
    V200,
    V110,
}

impl WfsVersion {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::V200 => "2.0.0",
            Self::V110 => "1.1.0",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            v if v.starts_with("2.0") => Some(Self::V200),
            v if v.starts_with("1.1") => Some(Self::V110),
            _ => None,
        }
    }

    /// Pick the first supported version from an `AcceptVersions` list.
    fn negotiate(list: &str) -> Result<Self, OwsError> {
        list.split(',').find_map(Self::parse).ok_or_else(|| {
            OwsError::new(
                "VersionNegotiationFailed",
                Some("AcceptVersions"),
                "supported versions are 2.0.0 and 1.1.0",
            )
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Operation {
    GetCapabilities,
    DescribeFeatureType { type_names: Vec<String> },
    GetFeature(GetFeature),
    ListStoredQueries,
    DescribeStoredQueries,
}

impl Operation {
    pub fn name(&self) -> &'static str {
        match self {
            Self::GetCapabilities => "GetCapabilities",
            Self::DescribeFeatureType { .. } => "DescribeFeatureType",
            Self::GetFeature(_) => "GetFeature",
            Self::ListStoredQueries => "ListStoredQueries",
            Self::DescribeStoredQueries => "DescribeStoredQueries",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GetFeature {
    pub type_names: Vec<String>,
    /// `[min_lon, min_lat, max_lon, max_lat]`.
    pub bbox: Option<Bbox>,
    pub resource_ids: Vec<String>,
    pub count: Option<usize>,
    pub start_index: usize,
    pub hits: bool,
    pub output_format: Option<String>,
    pub srs_name: Option<String>,
    pub property_names: Option<Vec<String>>,
    /// `GetFeatureById` stored query: the response is the bare feature.
    pub by_id: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WfsRequest {
    pub version: WfsVersion,
    /// Whether the client stated a version (OGC clients do; ad-hoc web callers usually don't).
    pub version_explicit: bool,
    pub output_format: Option<String>,
    pub op: Operation,
}

/// Split `a,b`, `(a)(b)` or `(a,b)(c)` into a flat list of names.
fn split_list(value: &str) -> Vec<String> {
    value
        .split([',', '(', ')'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_usize(params: &KvParams, keys: &[&str]) -> Result<Option<usize>, OwsError> {
    match params.get_any(keys) {
        None => Ok(None),
        Some(raw) => raw.parse::<usize>().map(Some).map_err(|_| {
            OwsError::invalid(
                keys[0],
                format!("{} must be a non-negative integer", keys[0]),
            )
        }),
    }
}

pub fn parse_kvp(params: &KvParams) -> Result<WfsRequest, OwsError> {
    if let Some(service) = params.get("SERVICE")
        && !service.eq_ignore_ascii_case("WFS")
    {
        return Err(OwsError::invalid("service", "SERVICE must be WFS"));
    }
    let request = params
        .get("REQUEST")
        .ok_or_else(|| OwsError::missing("request"))?;
    let explicit_version = params.get("VERSION");
    let (version, version_explicit) = match explicit_version {
        Some(v) => match WfsVersion::parse(v) {
            Some(version) => (version, true),
            None if request.eq_ignore_ascii_case("GetCapabilities") => (WfsVersion::V200, true),
            None => {
                return Err(OwsError::invalid(
                    "version",
                    format!("unsupported version {v}; use 2.0.0 or 1.1.0"),
                ));
            }
        },
        None => (WfsVersion::V200, false),
    };
    let output_format = params.get("OUTPUTFORMAT").map(str::to_owned);
    let op = match request.to_ascii_lowercase().as_str() {
        "getcapabilities" => {
            let version = match (explicit_version, params.get("ACCEPTVERSIONS")) {
                (_, Some(list)) => WfsVersion::negotiate(list)?,
                _ => version,
            };
            return Ok(WfsRequest {
                version,
                version_explicit,
                output_format,
                op: Operation::GetCapabilities,
            });
        }
        "describefeaturetype" => Operation::DescribeFeatureType {
            type_names: params
                .get_any(&["TYPENAMES", "TYPENAME"])
                .map(split_list)
                .unwrap_or_default(),
        },
        "liststoredqueries" => Operation::ListStoredQueries,
        "describestoredqueries" => Operation::DescribeStoredQueries,
        "getfeature" => Operation::GetFeature(parse_get_feature_kvp(params)?),
        "getpropertyvalue" | "transaction" | "lockfeature" | "getfeaturewithlock"
        | "createstoredquery" | "dropstoredquery" => {
            return Err(OwsError::new(
                "OperationNotSupported",
                Some(request),
                format!("{request} is not supported by this server"),
            ));
        }
        _ => {
            return Err(OwsError::invalid(
                "request",
                format!("unknown request {request}"),
            ));
        }
    };
    Ok(WfsRequest {
        version,
        version_explicit,
        output_format,
        op,
    })
}

fn parse_get_feature_kvp(params: &KvParams) -> Result<GetFeature, OwsError> {
    let mut query = GetFeature {
        type_names: params
            .get_any(&["TYPENAMES", "TYPENAME"])
            .map(split_list)
            .unwrap_or_default(),
        count: parse_usize(params, &["COUNT", "MAXFEATURES"])?,
        start_index: parse_usize(params, &["STARTINDEX"])?.unwrap_or(0),
        output_format: params.get("OUTPUTFORMAT").map(str::to_owned),
        srs_name: params.get("SRSNAME").map(str::to_owned),
        property_names: params.get("PROPERTYNAME").map(split_list),
        ..GetFeature::default()
    };
    query.hits = match params.get("RESULTTYPE") {
        None => false,
        Some(v) if v.eq_ignore_ascii_case("results") => false,
        Some(v) if v.eq_ignore_ascii_case("hits") => true,
        Some(v) => {
            return Err(OwsError::invalid(
                "resultType",
                format!("unknown resultType {v}"),
            ));
        }
    };
    if let Some(ids) = params.get_any(&["RESOURCEID", "FEATUREID"]) {
        query.resource_ids = split_list(ids);
    }
    if let Some(stored) = params.get("STOREDQUERY_ID") {
        if stored != GET_FEATURE_BY_ID {
            return Err(OwsError::invalid(
                "STOREDQUERY_ID",
                format!("unknown stored query {stored}"),
            ));
        }
        let id = params.get("ID").ok_or_else(|| OwsError::missing("ID"))?;
        query.resource_ids = vec![id.to_owned()];
        query.by_id = true;
    }
    let bbox = params.get("BBOX");
    let filter = params.get("FILTER");
    if bbox.is_some() && filter.is_some() {
        return Err(OwsError::invalid(
            "BBOX",
            "BBOX and FILTER are mutually exclusive",
        ));
    }
    if !query.resource_ids.is_empty() && (bbox.is_some() || filter.is_some()) {
        return Err(OwsError::invalid(
            "RESOURCEID",
            "RESOURCEID cannot be combined with BBOX or FILTER",
        ));
    }
    if let Some(bbox) = bbox {
        query.bbox = Some(parse_bbox_kvp(bbox)?);
    }
    if let Some(filter) = filter {
        let parsed = parse_xml(filter, query.srs_name.as_deref())?;
        apply_filter(&mut query, &parsed)?;
    }
    if query.type_names.is_empty() && query.resource_ids.is_empty() {
        return Err(OwsError::missing("typeNames"));
    }
    Ok(query)
}

/// Everything of interest collected from an XML request or filter document.
#[derive(Debug, Default)]
struct XmlDoc {
    root: String,
    service: Option<String>,
    version: Option<String>,
    output_format: Option<String>,
    count: Option<String>,
    start_index: Option<String>,
    result_type: Option<String>,
    accept_versions: Vec<String>,
    type_names: Vec<String>,
    query_srs: Option<String>,
    property_names: Vec<String>,
    bboxes: Vec<Bbox>,
    resource_ids: Vec<String>,
    stored_query: Option<String>,
    stored_id: Option<String>,
    has_filter: bool,
}

const FILTER_ELEMENTS: &[&str] = &[
    "Filter",
    "And",
    "BBOX",
    "ValueReference",
    "PropertyName",
    "Envelope",
    "lowerCorner",
    "upperCorner",
    "ResourceId",
    "FeatureId",
    "GmlObjectId",
];

fn xml_error(err: impl std::fmt::Display) -> OwsError {
    OwsError::new(
        "OperationParsingFailed",
        None,
        format!("invalid XML request: {err}"),
    )
}

fn parse_xml(body: &str, default_srs: Option<&str>) -> Result<XmlDoc, OwsError> {
    let mut reader = Reader::from_str(body);
    reader.config_mut().trim_text(true);
    let mut doc = XmlDoc::default();
    let mut stack: Vec<String> = Vec::new();
    let mut envelope_srs: Option<String> = None;
    let mut lower: Option<[f64; 2]> = None;
    let mut upper: Option<[f64; 2]> = None;
    let mut stored_param: Option<String> = None;
    loop {
        let event = reader.read_event().map_err(xml_error)?;
        let (element, is_empty) = match &event {
            Event::Start(e) => (Some(e.clone()), false),
            Event::Empty(e) => (Some(e.clone()), true),
            _ => (None, false),
        };
        if let Some(e) = element {
            let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
            let mut attrs = Vec::new();
            for attr in e.attributes().flatten() {
                let key = String::from_utf8_lossy(attr.key.local_name().as_ref()).into_owned();
                let value = attr
                    .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                    .map_err(xml_error)?
                    .into_owned();
                attrs.push((key, value));
            }
            let attr = |key: &str| {
                attrs
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(key))
                    .map(|(_, v)| v.clone())
            };
            let in_filter = name == "Filter" || stack.iter().any(|s| s == "Filter");
            if stack.is_empty() {
                doc.root = name.clone();
                doc.service = attr("service");
                doc.version = attr("version");
                doc.output_format = attr("outputFormat");
                doc.count = attr("count").or_else(|| attr("maxFeatures"));
                doc.start_index = attr("startIndex");
                doc.result_type = attr("resultType");
            }
            if in_filter {
                doc.has_filter = true;
                if !FILTER_ELEMENTS.contains(&name.as_str()) {
                    return Err(OwsError::new(
                        "OperationProcessingFailed",
                        Some("Filter"),
                        format!(
                            "filter operator {name} is not supported; only BBOX and ResourceId filters are available"
                        ),
                    ));
                }
                match name.as_str() {
                    "Envelope" => {
                        envelope_srs = attr("srsName");
                        lower = None;
                        upper = None;
                    }
                    "ResourceId" => doc.resource_ids.extend(attr("rid")),
                    "FeatureId" => doc.resource_ids.extend(attr("fid")),
                    "GmlObjectId" => doc.resource_ids.extend(attr("id")),
                    _ => {}
                }
            } else {
                match name.as_str() {
                    "Query" => {
                        if let Some(names) = attr("typeNames").or_else(|| attr("typeName")) {
                            doc.type_names.extend(split_list(&names));
                        }
                        if let Some(srs) = attr("srsName") {
                            doc.query_srs = Some(srs);
                        }
                    }
                    "StoredQuery" => doc.stored_query = attr("id"),
                    "Parameter" => stored_param = attr("name"),
                    _ => {}
                }
            }
            if !is_empty {
                stack.push(name);
            }
            continue;
        }
        match event {
            Event::Text(text) => {
                let text = text.xml10_content().map_err(xml_error)?.into_owned();
                let current = stack.last().map(String::as_str).unwrap_or_default();
                let parent = stack
                    .len()
                    .checked_sub(2)
                    .and_then(|i| stack.get(i))
                    .map(String::as_str)
                    .unwrap_or_default();
                let in_filter = stack.iter().any(|s| s == "Filter");
                match current {
                    "lowerCorner" | "upperCorner" if in_filter => {
                        let numbers: Vec<f64> = text
                            .split_whitespace()
                            .filter_map(|v| v.parse().ok())
                            .collect();
                        if numbers.len() < 2 {
                            return Err(OwsError::invalid(
                                "Filter",
                                "Envelope corners need two coordinates",
                            ));
                        }
                        let corner = Some([numbers[0], numbers[1]]);
                        if current == "lowerCorner" {
                            lower = corner;
                        } else {
                            upper = corner;
                        }
                    }
                    "TypeName" | "TypeNames" => doc.type_names.extend(split_list(&text)),
                    "Version" if parent == "AcceptVersions" => doc.accept_versions.push(text),
                    "PropertyName" if !in_filter && parent == "Query" => {
                        doc.property_names.extend(split_list(&text))
                    }
                    "Parameter"
                        if stored_param
                            .as_deref()
                            .is_some_and(|p| p.eq_ignore_ascii_case("ID")) =>
                    {
                        doc.stored_id = Some(text.trim().to_owned())
                    }
                    _ => {}
                }
            }
            Event::End(e) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                if name == "Envelope" && stack.iter().any(|s| s == "Filter") {
                    let (Some(l), Some(u)) = (lower, upper) else {
                        return Err(OwsError::invalid(
                            "Filter",
                            "Envelope needs lowerCorner and upperCorner",
                        ));
                    };
                    let srs = envelope_srs
                        .as_deref()
                        .or(doc.query_srs.as_deref())
                        .or(default_srs);
                    doc.bboxes
                        .push(normalize_bbox([l[0], l[1], u[0], u[1]], srs)?);
                }
                stack.pop();
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if doc.root.is_empty() {
        return Err(xml_error("empty document"));
    }
    Ok(doc)
}

fn apply_filter(query: &mut GetFeature, doc: &XmlDoc) -> Result<(), OwsError> {
    if !doc.resource_ids.is_empty() && !doc.bboxes.is_empty() {
        return Err(OwsError::new(
            "OperationProcessingFailed",
            Some("Filter"),
            "combining ResourceId with spatial operators is not supported",
        ));
    }
    query.resource_ids.extend(doc.resource_ids.iter().cloned());
    query.bbox = intersect_all(query.bbox, &doc.bboxes);
    Ok(())
}

/// Intersection of all boxes (an `And` of BBOX operators); an empty intersection matches nothing.
fn intersect_all(initial: Option<Bbox>, boxes: &[Bbox]) -> Option<Bbox> {
    let mut acc = initial;
    for b in boxes {
        acc = Some(match acc {
            None => *b,
            Some(a) => [
                a[0].max(b[0]),
                a[1].max(b[1]),
                a[2].min(b[2]),
                a[3].min(b[3]),
            ],
        });
    }
    acc
}

pub fn parse_xml_request(body: &str) -> Result<WfsRequest, OwsError> {
    let doc = parse_xml(body, None)?;
    if let Some(service) = doc.service.as_deref()
        && !service.eq_ignore_ascii_case("WFS")
    {
        return Err(OwsError::invalid("service", "service must be WFS"));
    }
    let version = match doc.version.as_deref() {
        Some(v) => Some(
            WfsVersion::parse(v)
                .ok_or_else(|| OwsError::invalid("version", format!("unsupported version {v}")))?,
        ),
        None => None,
    };
    let version_explicit = version.is_some();
    let version = version.unwrap_or(WfsVersion::V200);
    let op = match doc.root.as_str() {
        "GetCapabilities" => {
            let version = if doc.accept_versions.is_empty() {
                version
            } else {
                WfsVersion::negotiate(&doc.accept_versions.join(","))?
            };
            return Ok(WfsRequest {
                version,
                version_explicit,
                output_format: doc.output_format,
                op: Operation::GetCapabilities,
            });
        }
        "DescribeFeatureType" => Operation::DescribeFeatureType {
            type_names: doc.type_names.clone(),
        },
        "ListStoredQueries" => Operation::ListStoredQueries,
        "DescribeStoredQueries" => Operation::DescribeStoredQueries,
        "GetFeature" => {
            let parse_num =
                |value: &Option<String>, name: &str| -> Result<Option<usize>, OwsError> {
                    value
                        .as_deref()
                        .map(|v| {
                            v.trim().parse::<usize>().map_err(|_| {
                                OwsError::invalid(
                                    name,
                                    format!("{name} must be a non-negative integer"),
                                )
                            })
                        })
                        .transpose()
                };
            let mut query = GetFeature {
                type_names: doc.type_names.clone(),
                count: parse_num(&doc.count, "count")?,
                start_index: parse_num(&doc.start_index, "startIndex")?.unwrap_or(0),
                hits: doc
                    .result_type
                    .as_deref()
                    .is_some_and(|r| r.eq_ignore_ascii_case("hits")),
                output_format: doc.output_format.clone(),
                srs_name: doc.query_srs.clone(),
                property_names: (!doc.property_names.is_empty())
                    .then(|| doc.property_names.clone()),
                ..GetFeature::default()
            };
            if let Some(stored) = doc.stored_query.as_deref() {
                if stored != GET_FEATURE_BY_ID {
                    return Err(OwsError::invalid(
                        "StoredQuery",
                        format!("unknown stored query {stored}"),
                    ));
                }
                let id = doc
                    .stored_id
                    .clone()
                    .ok_or_else(|| OwsError::missing("ID"))?;
                query.resource_ids = vec![id];
                query.by_id = true;
            }
            apply_filter(&mut query, &doc)?;
            if query.type_names.is_empty() && query.resource_ids.is_empty() {
                return Err(OwsError::missing("typeNames"));
            }
            Operation::GetFeature(query)
        }
        other => {
            return Err(OwsError::new(
                "OperationNotSupported",
                Some(other),
                format!("{other} is not supported by this server"),
            ));
        }
    };
    Ok(WfsRequest {
        version,
        version_explicit,
        output_format: doc.output_format,
        op,
    })
}

/// Split a resource id `typeName.N` into the (unprefixed) type name and the zero-based index.
pub fn parse_resource_id(id: &str) -> Option<(String, usize)> {
    let (type_name, n) = id.rsplit_once('.')?;
    let n: usize = n.parse().ok()?;
    let type_name = type_name.rsplit(':').next().unwrap_or(type_name);
    (n >= 1 && !type_name.is_empty()).then(|| (type_name.to_owned(), n - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kvp(query: &str) -> Result<WfsRequest, OwsError> {
        parse_kvp(&KvParams::new(crate::middleware::serde_urlencoded_pairs(
            query,
        )))
    }

    fn get_feature(req: WfsRequest) -> GetFeature {
        match req.op {
            Operation::GetFeature(q) => q,
            other => panic!("expected GetFeature, got {other:?}"),
        }
    }

    #[test]
    fn parses_kvp_get_feature() {
        let req = kvp("service=WFS&version=2.0.0&request=GetFeature&typeNames=hkgeotiles:roads&count=5&startIndex=10&bbox=22.1,113.8,22.6,114.5,urn:ogc:def:crs:EPSG::4326&resultType=hits").unwrap();
        assert!(req.version_explicit);
        let q = get_feature(req);
        assert_eq!(q.type_names, vec!["hkgeotiles:roads"]);
        assert_eq!((q.count, q.start_index, q.hits), (Some(5), 10, true));
        assert_eq!(q.bbox, Some([113.8, 22.1, 114.5, 22.6]));

        let legacy = get_feature(kvp("REQUEST=GetFeature&TYPENAME=a,b&MAXFEATURES=3").unwrap());
        assert_eq!(legacy.type_names, vec!["a", "b"]);
        assert_eq!(legacy.count, Some(3));

        let by_id = get_feature(
            kvp("request=GetFeature&STOREDQUERY_ID=urn:ogc:def:query:OGC-WFS::GetFeatureById&ID=roads.4").unwrap(),
        );
        assert!(by_id.by_id);
        assert_eq!(by_id.resource_ids, vec!["roads.4"]);
    }

    #[test]
    fn rejects_bad_kvp() {
        assert_eq!(
            kvp("service=WFS").unwrap_err().code,
            "MissingParameterValue"
        );
        assert_eq!(
            kvp("request=GetFeature").unwrap_err().code,
            "MissingParameterValue"
        );
        assert_eq!(
            kvp("request=Transaction").unwrap_err().code,
            "OperationNotSupported"
        );
        assert_eq!(
            kvp("service=WMS&request=GetCapabilities").unwrap_err().code,
            "InvalidParameterValue"
        );
        assert_eq!(
            kvp("request=GetCapabilities&acceptversions=1.0.0")
                .unwrap_err()
                .code,
            "VersionNegotiationFailed"
        );
        assert_eq!(
            kvp("request=GetCapabilities&acceptversions=1.0.0,1.1.0")
                .unwrap()
                .version,
            WfsVersion::V110
        );
    }

    #[test]
    fn parses_xml_get_feature_with_bbox_filter() {
        let body = r#"<?xml version="1.0"?>
<wfs:GetFeature service="WFS" version="2.0.0" count="20" resultType="results"
  xmlns:wfs="http://www.opengis.net/wfs/2.0" xmlns:fes="http://www.opengis.net/fes/2.0" xmlns:gml="http://www.opengis.net/gml/3.2">
  <wfs:Query typeNames="hkgeotiles:roads" srsName="urn:ogc:def:crs:EPSG::4326">
    <wfs:PropertyName>name</wfs:PropertyName>
    <fes:Filter><fes:BBOX><fes:ValueReference>geometry</fes:ValueReference>
      <gml:Envelope srsName="urn:ogc:def:crs:EPSG::4326"><gml:lowerCorner>22.1 113.8</gml:lowerCorner><gml:upperCorner>22.6 114.5</gml:upperCorner></gml:Envelope>
    </fes:BBOX></fes:Filter>
  </wfs:Query>
</wfs:GetFeature>"#;
        let req = parse_xml_request(body).unwrap();
        assert_eq!(req.version, WfsVersion::V200);
        let q = get_feature(req);
        assert_eq!(q.type_names, vec!["hkgeotiles:roads"]);
        assert_eq!(q.count, Some(20));
        assert_eq!(q.bbox, Some([113.8, 22.1, 114.5, 22.6]));
        assert_eq!(q.property_names, Some(vec!["name".to_owned()]));
        assert_eq!(q.srs_name.as_deref(), Some("urn:ogc:def:crs:EPSG::4326"));
    }

    #[test]
    fn parses_xml_resource_ids_and_rejects_other_filters() {
        let body = r#"<GetFeature version="1.1.0" maxFeatures="2"><Query typeName="roads"><Filter><FeatureId fid="roads.2"/><FeatureId fid="roads.3"/></Filter></Query></GetFeature>"#;
        let req = parse_xml_request(body).unwrap();
        assert_eq!(req.version, WfsVersion::V110);
        let q = get_feature(req);
        assert_eq!(q.resource_ids, vec!["roads.2", "roads.3"]);
        assert_eq!(q.count, Some(2));

        let bad = r#"<GetFeature><Query typeNames="roads"><Filter><PropertyIsEqualTo><ValueReference>a</ValueReference><Literal>1</Literal></PropertyIsEqualTo></Filter></Query></GetFeature>"#;
        assert_eq!(
            parse_xml_request(bad).unwrap_err().code,
            "OperationProcessingFailed"
        );
        assert_eq!(
            parse_xml_request("<not xml").unwrap_err().code,
            "OperationParsingFailed"
        );

        let caps = parse_xml_request(
            r#"<GetCapabilities service="WFS"><AcceptVersions><Version>1.1.0</Version></AcceptVersions></GetCapabilities>"#,
        )
        .unwrap();
        assert_eq!(caps.version, WfsVersion::V110);
    }

    #[test]
    fn kvp_filter_parameter() {
        let filter = "<Filter><BBOX><PropertyName>geometry</PropertyName><Envelope srsName=\"EPSG:4326\"><lowerCorner>113.8 22.1</lowerCorner><upperCorner>114.5 22.6</upperCorner></Envelope></BBOX></Filter>";
        let encoded: String = filter.bytes().map(|b| format!("%{b:02X}")).collect();
        let q = get_feature(
            kvp(&format!(
                "request=GetFeature&typeNames=roads&filter={encoded}"
            ))
            .unwrap(),
        );
        assert_eq!(q.bbox, Some([113.8, 22.1, 114.5, 22.6]));
    }

    #[test]
    fn resource_ids() {
        assert_eq!(
            parse_resource_id("hkgeotiles:roads.3"),
            Some(("roads".to_owned(), 2))
        );
        assert_eq!(parse_resource_id("roads.0"), None);
        assert_eq!(parse_resource_id("roads"), None);
    }
}

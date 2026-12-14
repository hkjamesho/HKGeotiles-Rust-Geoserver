//! Helpers shared by the OGC services (WFS, WMTS): OWS exception reports and CRS handling.

use axum::{
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

use crate::{error::AppError, util::xml_escape};

/// An OWS 1.1 exception, rendered as an `ows:ExceptionReport`.
#[derive(Debug)]
pub struct OwsError {
    pub status: StatusCode,
    pub code: &'static str,
    pub locator: Option<String>,
    pub text: String,
    pub retry_after: Option<u64>,
}

impl OwsError {
    pub fn new(code: &'static str, locator: Option<&str>, text: impl Into<String>) -> Self {
        let status = match code {
            "NotFound" => StatusCode::NOT_FOUND,
            "NoApplicableCode" => StatusCode::INTERNAL_SERVER_ERROR,
            "OperationProcessingFailed" => StatusCode::INTERNAL_SERVER_ERROR,
            _ => StatusCode::BAD_REQUEST,
        };
        Self {
            status,
            code,
            locator: locator.map(str::to_owned),
            text: text.into(),
            retry_after: None,
        }
    }

    pub fn invalid(locator: &str, text: impl Into<String>) -> Self {
        Self::new("InvalidParameterValue", Some(locator), text)
    }

    pub fn missing(locator: &str) -> Self {
        Self::new(
            "MissingParameterValue",
            Some(locator),
            format!("parameter {locator} is required"),
        )
    }

    pub fn response(&self, version: &str) -> Response {
        let mut response = ows_exception(
            self.status,
            self.code,
            self.locator.as_deref(),
            &self.text,
            version,
        );
        if let Some(retry) = self.retry_after
            && let Ok(value) = HeaderValue::from_str(&retry.to_string())
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        response
    }
}

impl From<AppError> for OwsError {
    fn from(err: AppError) -> Self {
        match err {
            AppError::BadRequest(msg) => Self::new("InvalidParameterValue", None, msg),
            AppError::NotFound(msg) => Self::new("NotFound", None, msg),
            AppError::TooManyRequests {
                message,
                retry_after,
            } => Self {
                status: StatusCode::TOO_MANY_REQUESTS,
                code: "OperationProcessingFailed",
                locator: None,
                text: message,
                retry_after: Some(retry_after),
            },
            AppError::Internal(detail) => {
                tracing::error!("{detail}");
                Self::new("NoApplicableCode", None, "internal server error")
            }
            other => {
                let mut ows = Self::new("OperationProcessingFailed", None, other.message());
                ows.status = other.status();
                ows
            }
        }
    }
}

/// OWS 1.1 ExceptionReport document.
pub fn ows_exception(
    status: StatusCode,
    code: &str,
    locator: Option<&str>,
    text: &str,
    version: &str,
) -> Response {
    let locator = locator
        .map(|l| format!(" locator=\"{}\"", xml_escape(l)))
        .unwrap_or_default();
    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<ows:ExceptionReport xmlns:ows="http://www.opengis.net/ows/1.1" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="http://www.opengis.net/ows/1.1 http://schemas.opengis.net/ows/1.1.0/owsExceptionReport.xsd" version="{version}" xml:lang="en">
  <ows:Exception exceptionCode="{code}"{locator}>
    <ows:ExceptionText>{}</ows:ExceptionText>
  </ows:Exception>
</ows:ExceptionReport>
"#,
        xml_escape(text)
    );
    (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/xml; charset=utf-8"),
        )],
        body,
    )
        .into_response()
}

/// How a CRS identifier constrains coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrsKind {
    /// WGS84 with longitude first (`CRS:84`, `EPSG:4326` in the legacy form).
    LonLat,
    /// WGS84 with the EPSG-mandated latitude-first axis order (URN / HTTP URI forms).
    LatLon,
    /// Spherical Mercator metres.
    WebMercator,
    Unsupported,
}

pub fn classify_crs(crs: &str) -> CrsKind {
    let lower = crs.trim().to_ascii_lowercase();
    if lower.contains("crs84") || lower == "crs:84" {
        return CrsKind::LonLat;
    }
    let code = lower.rsplit([':', '/', '#']).next().unwrap_or_default();
    match code {
        "4326" => {
            let uri_form = lower.starts_with("urn:")
                || lower.starts_with("http://www.opengis.net/def/crs")
                || lower.starts_with("https://www.opengis.net/def/crs");
            if uri_form {
                CrsKind::LatLon
            } else {
                CrsKind::LonLat
            }
        }
        "3857" | "900913" | "3785" | "102100" | "102113" => CrsKind::WebMercator,
        _ => CrsKind::Unsupported,
    }
}

const EARTH_RADIUS: f64 = 6_378_137.0;

pub fn mercator_to_lonlat(x: f64, y: f64) -> (f64, f64) {
    let lon = (x / EARTH_RADIUS).to_degrees();
    let lat = (2.0 * (y / EARTH_RADIUS).exp().atan() - std::f64::consts::FRAC_PI_2).to_degrees();
    (lon, lat)
}

/// Normalise a bounding box given in `crs` (or the client's default when `None`) to
/// `[min_lon, min_lat, max_lon, max_lat]`.
///
/// Latitude-first input is detected leniently: when the declared order would put a value
/// outside ±90° into the latitude slot but the swapped order would not, the axes are swapped.
pub fn normalize_bbox(values: [f64; 4], crs: Option<&str>) -> Result<[f64; 4], OwsError> {
    if values.iter().any(|v| !v.is_finite()) {
        return Err(OwsError::invalid("BBOX", "BBOX values must be numbers"));
    }
    let kind = crs.map_or(CrsKind::LonLat, classify_crs);
    let [a, b, c, d] = values;
    let bbox = match kind {
        CrsKind::Unsupported => {
            return Err(OwsError::invalid(
                "BBOX",
                format!(
                    "unsupported CRS {}; use EPSG:4326, CRS:84 or EPSG:3857",
                    crs.unwrap_or_default()
                ),
            ));
        }
        CrsKind::WebMercator => {
            let (x1, y1) = mercator_to_lonlat(a, b);
            let (x2, y2) = mercator_to_lonlat(c, d);
            [x1, y1, x2, y2]
        }
        CrsKind::LonLat | CrsKind::LatLon => {
            let lat_first = kind == CrsKind::LatLon;
            let fits = |lon1: f64, lat1: f64, lon2: f64, lat2: f64| {
                lat1.abs() <= 90.0
                    && lat2.abs() <= 90.0
                    && lon1.abs() <= 180.0
                    && lon2.abs() <= 180.0
            };
            let as_lon_lat = [a, b, c, d];
            let as_lat_lon = [b, a, d, c];
            let (preferred, alternative) = if lat_first {
                (as_lat_lon, as_lon_lat)
            } else {
                (as_lon_lat, as_lat_lon)
            };
            let ok = |v: [f64; 4]| fits(v[0], v[1], v[2], v[3]);
            if ok(preferred) || !ok(alternative) {
                preferred
            } else {
                alternative
            }
        }
    };
    if bbox[0] > bbox[2] || bbox[1] > bbox[3] {
        return Err(OwsError::invalid(
            "BBOX",
            "BBOX lower corner must not exceed the upper corner",
        ));
    }
    Ok(bbox)
}

/// Parse `minx,miny,maxx,maxy[,crs]`.
pub fn parse_bbox_kvp(value: &str) -> Result<[f64; 4], OwsError> {
    let parts: Vec<&str> = value.split(',').map(str::trim).collect();
    if parts.len() != 4 && parts.len() != 5 {
        return Err(OwsError::invalid(
            "BBOX",
            "BBOX must be minx,miny,maxx,maxy[,crs]",
        ));
    }
    let mut numbers = [0.0; 4];
    for (slot, part) in numbers.iter_mut().zip(&parts) {
        *slot = part
            .parse()
            .map_err(|_| OwsError::invalid("BBOX", "BBOX values must be numbers"))?;
    }
    normalize_bbox(numbers, parts.get(4).copied().filter(|c| !c.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crs_axis_order() {
        assert_eq!(classify_crs("EPSG:4326"), CrsKind::LonLat);
        assert_eq!(classify_crs("urn:ogc:def:crs:EPSG::4326"), CrsKind::LatLon);
        assert_eq!(
            classify_crs("http://www.opengis.net/def/crs/EPSG/0/4326"),
            CrsKind::LatLon
        );
        assert_eq!(
            classify_crs("urn:ogc:def:crs:OGC:1.3:CRS84"),
            CrsKind::LonLat
        );
        assert_eq!(classify_crs("EPSG:3857"), CrsKind::WebMercator);
        assert_eq!(classify_crs("EPSG:2326"), CrsKind::Unsupported);
    }

    #[test]
    fn bbox_normalisation() {
        let hk = [113.8, 22.1, 114.5, 22.6];
        assert_eq!(parse_bbox_kvp("113.8,22.1,114.5,22.6").unwrap(), hk);
        assert_eq!(
            parse_bbox_kvp("22.1,113.8,22.6,114.5,urn:ogc:def:crs:EPSG::4326").unwrap(),
            hk
        );
        // Latitude-first values without a CRS are detected.
        assert_eq!(parse_bbox_kvp("22.1,113.8,22.6,114.5").unwrap(), hk);
        // Longitude-first values with a URN CRS (a common client mistake) are tolerated.
        assert_eq!(
            parse_bbox_kvp("113.8,22.1,114.5,22.6,urn:ogc:def:crs:EPSG::4326").unwrap(),
            hk
        );
        let merc =
            parse_bbox_kvp("12668158.05,2523535.67,12746081.70,2583716.55,EPSG:3857").unwrap();
        assert!((merc[0] - 113.8).abs() < 1e-6 && (merc[3] - 22.6).abs() < 1e-6);
        assert!(parse_bbox_kvp("1,2,3").is_err());
        assert!(parse_bbox_kvp("114.5,22.6,113.8,22.1").is_err());
        assert!(parse_bbox_kvp("1,2,3,4,EPSG:2326").is_err());
    }
}

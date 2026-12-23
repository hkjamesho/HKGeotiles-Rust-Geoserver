use std::path::PathBuf;

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use hkgeotiles_server::{Config, app, state::AppState};
use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

async fn setup() -> (
    TempDir,
    axum::Router,
    AppState,
    hkgeotiles_server::Background,
) {
    let temp = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.storage.mbtiles_dir = temp.path().join("mbtiles");
    config.storage.geojson_dir = temp.path().join("geojson");
    config.storage.db_path = temp.path().join("server.db");
    config.storage.chunks_dir = Some(temp.path().join("chunks"));
    config.auth.admin_password_hash = Some(bcrypt::hash("test-password-123", 4).unwrap());
    let (state, background) = AppState::build(config).unwrap();
    let app = app(state.clone());
    (temp, app, state, background)
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    password: Option<&str>,
    body: Body,
    content_type: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("user-agent", "Mozilla/5.0 AdminApiTest");
    if let Some(password) = password {
        builder = builder.header("authorization", format!("Bearer {password}"));
    }
    if let Some(content_type) = content_type {
        builder = builder.header("content-type", content_type);
    }
    let response = app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"body": String::from_utf8_lossy(&bytes)}));
    (status, value)
}

#[tokio::test]
async fn admin_auth_and_dataset_crud() {
    let (_temp, app, state, background) = setup().await;
    let (status, _) = call(
        &app,
        "GET",
        "/api/admin/datasets",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, data) = call(
        &app,
        "POST",
        "/api/admin/datasets",
        Some("test-password-123"),
        Body::from(
            json!({
                "id": "test-map",
                "nameEn": "Test map",
                "nameZh": "測試地圖",
                "categoryId": "test",
                "category": "Test",
                "description": "",
                "resolution": "1m",
                "updated": "2026-01-01",
                "format": "png",
                "sizeGb": "0",
                "tileCount": "0",
                "crs": "EPSG:3857",
                "license": "open"
            })
            .to_string(),
        ),
        Some("application/json"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{data}");
    assert_eq!(data["dataset"]["id"], "test-map");

    let (status, data) = call(
        &app,
        "GET",
        "/api/admin/datasets",
        Some("test-password-123"),
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{data}");
    assert_eq!(data.as_array().unwrap().len(), 1);

    let (status, data) = call(
        &app,
        "PATCH",
        "/api/admin/datasets",
        Some("test-password-123"),
        Body::from(
            json!({
                "id": "test-map",
                "nameEn": "Renamed map",
                "nameZh": "新名稱",
                "description": "Updated description"
            })
            .to_string(),
        ),
        Some("application/json"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{data}");
    assert_eq!(data["dataset"]["nameEn"], "Renamed map");
    assert_eq!(data["dataset"]["description"], "Updated description");

    let (status, _) = call(
        &app,
        "DELETE",
        "/api/admin/datasets?id=test-map",
        Some("test-password-123"),
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    background.shutdown(&state).await;
}

#[tokio::test]
async fn initial_password_must_be_changed_before_admin_use() {
    let temp = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.storage.mbtiles_dir = temp.path().join("mbtiles");
    config.storage.geojson_dir = temp.path().join("geojson");
    config.storage.db_path = temp.path().join("server.db");
    config.storage.chunks_dir = Some(temp.path().join("chunks"));
    let (state, background) = AppState::build(config).unwrap();
    let app = app(state.clone());

    let (status, data) = call(&app, "GET", "/api/admin/auth", None, Body::empty(), None).await;
    assert_eq!(status, StatusCode::OK, "{data}");
    assert_eq!(data["configured"], true);
    assert_eq!(data["mustChangePassword"], true);

    let (status, _) = call(
        &app,
        "GET",
        "/api/admin/datasets",
        Some("password"),
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, data) = call(
        &app,
        "POST",
        "/api/admin/auth",
        None,
        Body::from(json!({"password": "password"}).to_string()),
        Some("application/json"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{data}");
    assert_eq!(data["mustChangePassword"], true);
    let token = data["token"].as_str().unwrap();

    let (status, _) = call(
        &app,
        "GET",
        "/api/admin/datasets",
        Some(token),
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, data) = call(
        &app,
        "PUT",
        "/api/admin/auth/password",
        Some(token),
        Body::from(
            json!({"currentPassword": "password", "newPassword": "replacement-password"})
                .to_string(),
        ),
        Some("application/json"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{data}");
    let token = data["token"].as_str().unwrap();

    let (status, data) = call(
        &app,
        "GET",
        "/api/admin/datasets",
        Some(token),
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{data}");
    background.shutdown(&state).await;
}

#[tokio::test]
async fn access_logs_report_service_ip_and_client_type() {
    let (_temp, app, state, background) = setup().await;
    state
        .db
        .call(|conn| {
            conn.execute(
                "INSERT INTO tile_access_log
                 (dataset_id, filename, ip, bytes, status_code, zoom, user_agent, referer)
                 VALUES ('map', 'map.mbtiles', '192.0.2.10', 1234, 200, 12, 'Mozilla/5.0 Chrome/120', 'https://example.test')",
                [],
            )?;
            conn.execute(
                "INSERT INTO wfs_access_log
                 (ip, request_type, type_names, output_format, status_code, bytes, user_agent)
                 VALUES ('192.0.2.20', 'GetFeature', 'hkgt:sites', 'application/json', 200, 2345, 'QGIS/3.34')",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let (status, data) = call(
        &app,
        "GET",
        "/api/admin/access-logs?days=1&limit=20",
        Some("test-password-123"),
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{data}");
    assert_eq!(data["summary"]["requests"], 2);
    assert_eq!(data["summary"]["bytes"], 3579);
    assert_eq!(data["summary"]["uniqueIps"], 2);
    assert_eq!(data["summary"]["byClientType"]["Browser"], 1);
    assert_eq!(data["summary"]["byClientType"]["GIS"], 1);
    assert!(
        data["logs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["ip"] == "192.0.2.20" && row["clientType"] == "GIS")
    );

    let (status, public) = call(&app, "GET", "/api/status", None, Body::empty(), None).await;
    assert_eq!(status, StatusCode::OK, "{public}");
    assert_eq!(public["usage24h"]["tileRequests"], 1);
    assert_eq!(public["usage24h"]["wfsRequests"], 1);
    assert_eq!(public["usage24h"]["uniqueClients"], 2);
    assert_eq!(public["usage24h"]["byClientType"]["GIS"], 1);
    assert!(public["usage24h"].get("ip").is_none());
    background.shutdown(&state).await;
}

#[tokio::test]
async fn chunked_mbtiles_upload_is_validated_and_registered() {
    let (temp, app, state, background) = setup().await;
    let source = temp.path().join("source.mbtiles");
    {
        let conn = Connection::open(&source).unwrap();
        conn.execute_batch(
            "CREATE TABLE metadata (name TEXT, value TEXT);
             CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB);
             INSERT INTO metadata (name, value) VALUES ('format', 'png');
             INSERT INTO tiles VALUES (0, 0, 0, X'89504E470D0A1A0A');",
        )
        .unwrap();
    }
    let archive = std::fs::read(source).unwrap();
    let (status, response) = call(
        &app,
        "POST",
        "/api/admin/mbtiles/upload-chunk?uploadId=up-001&chunkIndex=0&totalChunks=1",
        Some("test-password-123"),
        Body::from(archive),
        Some("application/octet-stream"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");

    let (status, response) = call(
        &app,
        "POST",
        "/api/admin/mbtiles/upload-assemble",
        Some("test-password-123"),
        Body::from(
            json!({
                "uploadId": "up-001",
                "filename": "test-map.mbtiles",
                "datasetId": "test-map",
                "zoomMin": 0,
                "zoomMax": 0
            })
            .to_string(),
        ),
        Some("application/json"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["filename"], "test-map.mbtiles");
    assert_eq!(response["tileCount"], 1);
    assert!(
        PathBuf::from(&state.config.storage.mbtiles_dir)
            .join("test-map.mbtiles")
            .is_file()
    );
    let (status, response) = call(
        &app,
        "GET",
        "/api/wmts/test-map/0/0/0.png",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let (status, response) = call(
        &app,
        "PATCH",
        "/api/admin/mbtiles",
        Some("test-password-123"),
        Body::from(json!({"id": "test-map", "wmtsEnabled": true}).to_string()),
        Some("application/json"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["dataset"]["wmtsEnabled"], true);

    for uri in [
        "/api/wmts?SERVICE=WMS&REQUEST=GetCapabilities",
        "/api/wmts?SERVICE=WMTS&REQUEST=GetCapabilities",
    ] {
        let (status, response) = call(&app, "GET", uri, None, Body::empty(), None).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let xml = response["body"].as_str().unwrap();
        assert!(xml.contains("<ows:Identifier>test-map</ows:Identifier>"));
        assert!(xml.contains("/api/wmts/test-map/{TileMatrix}/{TileRow}/{TileCol}.png"));
    }

    let (status, response) = call(
        &app,
        "GET",
        "/api/admin/mbtiles",
        Some("test-password-123"),
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response[0]["segments"][0]["filename"], "test-map.mbtiles");

    let (status, _) = call(
        &app,
        "GET",
        "/api/tiles/dataset/test-map/0/0/0",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        &app,
        "GET",
        "/api/tiles/dataset/test-map/0/0/0.png",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, available) = call(
        &app,
        "GET",
        "/api/datasets/available",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{available}");
    assert!(
        available[0]["xyzUrlPng"]
            .as_str()
            .unwrap()
            .ends_with("/api/tiles/dataset/test-map/{z}/{x}/{y}.png")
    );
    assert!(
        available[0]["wmsCapabilitiesUrl"]
            .as_str()
            .unwrap()
            .contains("/api/wms?SERVICE=WMS&REQUEST=GetCapabilities")
    );
    let (status, wms) = call(
        &app,
        "GET",
        "/api/wms?SERVICE=WMS&REQUEST=GetCapabilities&VERSION=1.3.0",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{wms}");
    let wms_xml = wms["body"].as_str().unwrap();
    assert!(wms_xml.contains("<Name>test-map</Name>"));
    assert!(wms_xml.contains("EPSG:3857"));
    assert!(wms_xml.contains("EPSG:4326"));
    let (status, _) = call(
        &app,
        "GET",
        "/api/wms?SERVICE=WMS&REQUEST=GetMap&VERSION=1.3.0&LAYERS=test-map&CRS=EPSG:3857&BBOX=-20037508,20037508,20037508,-20037508&WIDTH=64&HEIGHT=64&FORMAT=image/png",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        &app,
        "GET",
        "/api/wmts/test-map/0/0/0.png",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        &app,
        "GET",
        "/api/wmts?SERVICE=WMTS&REQUEST=GetTile&LAYER=test-map&TILEMATRIXSET=GoogleMapsCompatible&TILEMATRIX=0&TILEROW=0&TILECOL=0",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        &app,
        "PATCH",
        "/api/admin/mbtiles",
        Some("test-password-123"),
        Body::from(json!({"id": "test-map", "wmtsEnabled": false}).to_string()),
        Some("application/json"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, response) = call(
        &app,
        "GET",
        "/api/wmts?SERVICE=WMS&REQUEST=GetCapabilities",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !response["body"]
            .as_str()
            .unwrap()
            .contains("<ows:Identifier>test-map</ows:Identifier>")
    );
    let (status, wms) = call(
        &app,
        "GET",
        "/api/wms?SERVICE=WMS&REQUEST=GetCapabilities",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !wms["body"]
            .as_str()
            .unwrap()
            .contains("<Name>test-map</Name>")
    );
    let (status, _) = call(
        &app,
        "GET",
        "/api/wmts/test-map/0/0/0.png",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    background.shutdown(&state).await;
}

#[tokio::test]
async fn ogc_capabilities_and_embedded_admin_are_served() {
    let (_temp, app, state, background) = setup().await;
    let (status, response) = call(
        &app,
        "GET",
        "/api/wmts?SERVICE=WMTS&REQUEST=GetCapabilities",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        response["body"]
            .as_str()
            .unwrap()
            .contains("version=\"1.0.0\"")
    );
    for uri in [
        "/api/wmts?SERVICE=WMS&REQUEST=GetMap",
        "/api/wmts?SERVICE=WMS",
        "/api/wmts?SERVICE=WFS&REQUEST=GetCapabilities",
    ] {
        let (status, _) = call(&app, "GET", uri, None, Body::empty(), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    let (status, response) = call(
        &app,
        "GET",
        "/api/wfs?SERVICE=WFS&REQUEST=GetCapabilities",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        response["body"]
            .as_str()
            .unwrap()
            .contains("WFS_Capabilities")
    );

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin/")
                .header("user-agent", "Mozilla/5.0 AdminApiTest")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(String::from_utf8_lossy(&html).contains("/admin/app.js"));
    background.shutdown(&state).await;
}

#[tokio::test]
async fn wfs_bbox_filter_and_paged_feature_id_return_valid_statuses() {
    let (_temp, app, state, background) = setup().await;
    let filename = "points.geojson";
    let geojson = br#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"name":"Harbour"},"geometry":{"type":"Point","coordinates":[114.1,22.3]}}]}"#;
    std::fs::write(state.config.storage.geojson_dir.join(filename), geojson).unwrap();
    state
        .db
        .with_conn(|conn| {
            conn.execute(
                "INSERT INTO wfs_layers
                 (id, type_name, title_en, title_zh, abstract, filename, original_name,
                  file_size, feature_count, geometry_type)
                 VALUES ('poi-id', 'poi', 'Points', '', '', ?1, 'points.geojson', ?2, 1, 'Point')",
                rusqlite::params![filename, geojson.len() as i64],
            )?;
            Ok(())
        })
        .unwrap();

    let (status, response) = call(
        &app,
        "GET",
        "/api/wfs?SERVICE=WFS&REQUEST=GetFeature&typeNames=poi&outputFormat=application%2Fjson&BBOX=113.9%2C22.2%2C114.2%2C22.4",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["features"][0]["properties"]["name"], "Harbour");

    let (status, response) = call(
        &app,
        "GET",
        "/api/wfs?SERVICE=WFS&REQUEST=GetFeature&STOREDQUERY_ID=urn%3Aogc%3Adef%3Aquery%3AOGC-WFS%3A%3AGetFeatureById&ID=poi.0&STARTINDEX=1&OUTPUTFORMAT=application%2Fjson",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{response}");

    let (status, _) = call(
        &app,
        "GET",
        "/api/geojson?file=points.geojson",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    state
        .db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE wfs_layers SET is_active = 0 WHERE id = 'poi-id'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let (status, _) = call(
        &app,
        "GET",
        "/api/geojson?file=points.geojson",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    std::fs::write(
        state.config.storage.mbtiles_dir.join("secret.mbtiles"),
        b"not a tileset",
    )
    .unwrap();
    state
        .db
        .with_conn(|conn| {
            conn.execute(
                "INSERT INTO datasets (id, name_en, mbtiles_filename, wmts_enabled, is_hidden)
                 VALUES ('unpublished', 'Unpublished', 'secret.mbtiles', 0, 0)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let (status, catalogue) = call(&app, "GET", "/api/datasets", None, Body::empty(), None).await;
    assert_eq!(status, StatusCode::OK, "{catalogue}");
    assert!(
        !catalogue.to_string().contains("secret.mbtiles"),
        "{catalogue}"
    );
    let (status, _) = call(
        &app,
        "GET",
        "/api/tiles/secret.mbtiles/0/0/0",
        None,
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    background.shutdown(&state).await;
}

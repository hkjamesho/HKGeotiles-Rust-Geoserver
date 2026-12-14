# HKGeotiles-Rust-Geoserver

A Rust-based geospatial tile server for Hong Kong geodata.

## Run

```sh
cargo run
```

The server listens on `0.0.0.0:8080` by default. Set `PORT` to use a different port.

## Endpoints

- `GET /health` - returns `OK`
- `GET /tiles/{z}/{x}/{y}` - validates XYZ tile coordinates and currently returns `501 Not Implemented`

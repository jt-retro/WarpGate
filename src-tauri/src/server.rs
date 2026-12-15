use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use axum_server::tls_rustls::RustlsConfig;
use axum_server::Handle;
use futures_util::{SinkExt, StreamExt};
use qrcode::render::svg;
use qrcode::QrCode;
use serde_json::{json, Value};
use sysinfo::System;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter, SeekFrom};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tower_http::cors::{Any, CorsLayer};

use crate::audio_mixer;
use crate::state::{
    gen_id, gen_pin, now_clock_str, now_unix, parse_device_name, parse_device_os, prettify_model,
    safe_filename, AppState, MacroButton, PendingApproval, RawPhoneConn, HTTP_PORT, HTTPS_PORT,
};
use crate::tls_cert;
use crate::win_controls;
use crate::zip_pack;

// Embedded frontend assets — zero loose static files needed in the final .exe!
const INDEX_HTML: &str = include_str!("../../ui/index.html");
const PHONE_HTML: &str = include_str!("../../ui/phone.html");
const MANIFEST_JSON: &str = include_str!("../../ui/manifest.json");
const ICON_192: &[u8] = include_bytes!("../../ui/icon-192.png");
const ICON_512: &[u8] = include_bytes!("../../ui/icon-512.png");

type Shared = Arc<AppState>;

fn is_localhost(ip: &str) -> bool {
    ip == "127.0.0.1" || ip == "::1" || ip == "localhost"
}

fn client_ip_str(addr: SocketAddr) -> String {
    addr.ip().to_string()
}

fn verify_http(
    state: &Shared,
    ip: &str,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
    allow_local: bool,
    require_trusted: bool,
) -> Result<(), (StatusCode, Json<Value>)> {
    if !win_controls::is_allowed_lan_ip(ip) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({"detail": "Only local home LAN connections are allowed."})),
        ));
    }
    if allow_local && is_localhost(ip) {
        return Ok(());
    }
    let mut d = state.data.lock().unwrap();
    if d.denied_ips.contains(ip) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({"detail": "Device was denied access on PC."})),
        ));
    }
    let lock_rem = AppState::is_locked_out_locked(&mut d, ip);
    if lock_rem > 0 {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"detail": format!("Too many wrong codes. Try again in {lock_rem}s.")})),
        ));
    }
    let supplied = query
        .get("token")
        .map(|s| s.as_str())
        .or_else(|| headers.get("X-Warp-Token").and_then(|v| v.to_str().ok()))
        .unwrap_or("");
    if supplied.to_uppercase() != d.pin {
        AppState::record_pin_fail_locked(&mut d, ip);
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({"detail": "Invalid or missing pairing code."})),
        ));
    }
    AppState::clear_pin_fails_locked(&mut d, ip);
    if require_trusted && !AppState::is_trusted_locked(&d, ip) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({"detail": "Waiting for device approval on PC."})),
        ));
    }
    Ok(())
}

fn require_local(ip: &str) -> Result<(), (StatusCode, Json<Value>)> {
    if is_localhost(ip) {
        Ok(())
    } else {
        Err((StatusCode::FORBIDDEN, Json(json!({"detail": "Local PC only."}))))
    }
}

fn ws_verify_phone(state: &Shared, ip: &str, token: &str, require_trusted: bool) -> u16 {
    if !win_controls::is_allowed_lan_ip(ip) {
        return 4403;
    }
    if !is_localhost(ip) {
        let mut d = state.data.lock().unwrap();
        if d.denied_ips.contains(ip) {
            return 4403;
        }
        if AppState::is_locked_out_locked(&mut d, ip) > 0 {
            return 4429;
        }
        if token.to_uppercase() != d.pin {
            AppState::record_pin_fail_locked(&mut d, ip);
            return 4403;
        }
        AppState::clear_pin_fails_locked(&mut d, ip);
        if require_trusted && !AppState::is_trusted_locked(&d, ip) {
            return 4401;
        }
    }
    0
}

async fn lan_only_mw(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let ip = client_ip_str(addr);
    if !win_controls::is_allowed_lan_ip(&ip) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"detail": "Blocked: WarpGate only accepts local home LAN connections."})),
        )
            .into_response();
    }
    next.run(req).await
}

// ==================== PAGES & PWA ASSETS ====================
async fn root_page(ConnectInfo(addr): ConnectInfo<SocketAddr>) -> Response {
    let ip = client_ip_str(addr);
    let html = if is_localhost(&ip) { INDEX_HTML } else { PHONE_HTML };
    let mut resp = ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response();
    resp.headers_mut().insert(
        "Accept-CH",
        HeaderValue::from_static("Sec-CH-UA-Model, Sec-CH-UA-Platform, Sec-CH-UA-Platform-Version"),
    );
    resp
}

async fn phone_page() -> Response {
    let mut resp = ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], PHONE_HTML).into_response();
    resp.headers_mut().insert(
        "Accept-CH",
        HeaderValue::from_static("Sec-CH-UA-Model, Sec-CH-UA-Platform, Sec-CH-UA-Platform-Version"),
    );
    resp
}

async fn manifest_json() -> Response {
    ([(header::CONTENT_TYPE, "application/manifest+json")], MANIFEST_JSON).into_response()
}

async fn icon_192() -> Response {
    ([(header::CONTENT_TYPE, "image/png")], ICON_192).into_response()
}

async fn icon_512() -> Response {
    ([(header::CONTENT_TYPE, "image/png")], ICON_512).into_response()
}

// ==================== INFO & PAIRING ====================
async fn api_info(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    Json(state.summary_json()).into_response()
}

async fn api_rotate_pin(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(e) = require_local(&client_ip_str(addr)) {
        return e.into_response();
    }
    let new_pin = gen_pin(6);
    {
        let mut d = state.data.lock().unwrap();
        d.pin = new_pin.clone();
    }
    state.broadcast_desktop(&json!({"type": "state", "data": state.summary_json()}));
    Json(json!({"ok": true, "pin": new_pin})).into_response()
}

async fn api_settings(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    {
        let mut d = state.data.lock().unwrap();
        if let Some(v) = body.get("auto_sync_pc_clip").and_then(|x| x.as_bool()) {
            d.auto_sync_pc_clip = v;
        }
        if let Some(v) = body.get("auto_copy_from_phone").and_then(|x| x.as_bool()) {
            d.auto_copy_from_phone = v;
        }
    }
    state.broadcast_desktop(&json!({"type": "state", "data": state.summary_json()}));
    Json(json!({"ok": true})).into_response()
}

async fn api_settings_drop_dir(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = require_local(&client_ip_str(addr)) {
        return e.into_response();
    }
    let res = if body.get("reset").and_then(|v| v.as_bool()).unwrap_or(false) {
        state.reset_drop_dir()
    } else if let Some(p) = body.get("path").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
        state.set_drop_dir(std::path::PathBuf::from(p))
    } else {
        Err("Missing folder path".to_string())
    };
    match res {
        Ok(dir) => Json(json!({"ok": true, "drop_dir": dir.to_string_lossy()})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": e}))).into_response(),
    }
}

async fn api_qr_svg(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let ip = q
        .get("ip")
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            win_controls::get_safe_lan_interfaces()
                .first()
                .map(|i| i.ip.clone())
                .unwrap_or_else(|| "127.0.0.1".to_string())
        });
    let scheme = q.get("scheme").map(|s| s.as_str()).unwrap_or("https");
    let (pin, https_ready) = {
        let d = state.data.lock().unwrap();
        (d.pin.clone(), d.https_ready)
    };
    let use_https = scheme.eq_ignore_ascii_case("https") && https_ready;
    let url = if use_https {
        format!("https://{ip}:{HTTPS_PORT}/phone?token={pin}")
    } else {
        format!("http://{ip}:{HTTP_PORT}/phone?token={pin}")
    };

    let Ok(code) = QrCode::new(url.as_bytes()) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let svg_str = code
        .render::<svg::Color>()
        .min_dimensions(200, 200)
        .quiet_zone(true)
        .dark_color(svg::Color("#0b1220"))
        .light_color(svg::Color("#ffffff"))
        .build();
    ([(header::CONTENT_TYPE, "image/svg+xml")], svg_str).into_response()
}

async fn api_ca_crt(State(state): State<Shared>) -> Response {
    let path = state.data.lock().unwrap().ca_cert_path.clone();
    let Some(p) = path else {
        return (StatusCode::NOT_FOUND, "CA cert unavailable").into_response();
    };
    match tokio::fs::read(&p).await {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, "application/x-x509-ca-cert"),
                (header::CONTENT_DISPOSITION, "attachment; filename=\"WarpGate-CA.crt\""),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

// ==================== FILES ====================
async fn api_file_upload(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    body: Body,
) -> Response {
    let ip = client_ip_str(addr);
    if let Err(e) = verify_http(&state, &ip, &headers, &q, true, true) {
        return e.into_response();
    }
    let raw_name = q
        .get("filename")
        .cloned()
        .or_else(|| headers.get("X-Filename").and_then(|v| v.to_str().ok()).map(|s| s.to_string()))
        .unwrap_or_else(|| "file.bin".to_string());
    let decoded = urlencoding::decode(&raw_name).map(|s| s.into_owned()).unwrap_or(raw_name);
    let final_name = state.unique_drop_name(&safe_filename(&decoded));
    let dest = state.drop_dir().join(&final_name);

    let Ok(file) = File::create(&dest).await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to create file").into_response();
    };
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    let mut stream = body.into_data_stream();
    let mut total: u64 = 0;
    while let Some(chunk_res) = stream.next().await {
        match chunk_res {
            Ok(bytes) => {
                if writer.write_all(&bytes).await.is_err() {
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
                total += bytes.len() as u64;
            }
            Err(_) => return StatusCode::BAD_REQUEST.into_response(),
        }
    }
    let _ = writer.flush().await;

    let copy_clip = q.get("copy_clip").map(|v| v == "1").unwrap_or(false);
    let copied_to_clipboard = if copy_clip && total > 0 && total <= 25 * 1024 * 1024 {
        if let Ok(img_bytes) = tokio::fs::read(&dest).await {
            tokio::task::spawn_blocking(move || win_controls::set_clipboard_image_bytes(&img_bytes))
                .await
                .unwrap_or(false)
        } else {
            false
        }
    } else {
        false
    };

    let req_origin = q.get("origin").map(|s| s.as_str()).unwrap_or("");
    let origin = if req_origin == "pc" || req_origin == "phone" {
        req_origin.to_string()
    } else if is_localhost(&ip) {
        "pc".to_string()
    } else {
        "phone".to_string()
    };

    {
        let mut d = state.data.lock().unwrap();
        d.file_origins.insert(final_name.clone(), origin.clone());
    }
    let files = state.list_drop_files();
    state.broadcast_all(&json!({
        "type": "files_updated",
        "files": files,
        "uploaded": final_name,
        "origin": origin
    }));
    Json(json!({
        "ok": true,
        "name": final_name,
        "size": total,
        "origin": origin,
        "copied_to_clipboard": copied_to_clipboard,
        "files": files
    }))
    .into_response()
}

async fn api_file_download(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    AxumPath(filename): AxumPath<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let decoded = urlencoding::decode(&filename).map(|s| s.into_owned()).unwrap_or(filename);
    let safe = safe_filename(&decoded);
    let path = state.drop_dir().join(&safe);
    if !path.is_file() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mime = mime_guess::from_path(&path).first_or_octet_stream().to_string();
    let inline = q.get("inline").map(|s| s == "1").unwrap_or(false);

    let Ok(mut file) = File::open(&path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(meta) = file.metadata().await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let total_len = meta.len();

    // Parse optional HTTP Range header (bytes=start-end) for instant video scrubbing & resumable large downloads
    let mut start: u64 = 0;
    let mut end: u64 = total_len.saturating_sub(1);
    let mut is_partial = false;

    if total_len > 0 {
        if let Some(range_val) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
            if let Some(spec) = range_val.strip_prefix("bytes=") {
                if let Some((s_str, e_str)) = spec.split_once('-') {
                    if s_str.is_empty() {
                        if let Ok(suffix) = e_str.trim().parse::<u64>() {
                            if suffix > 0 {
                                start = total_len.saturating_sub(suffix);
                                end = total_len - 1;
                                is_partial = true;
                            }
                        }
                    } else if let Ok(s) = s_str.trim().parse::<u64>() {
                        if s >= total_len {
                            let mut r = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{total_len}")) {
                                r.headers_mut().insert(header::CONTENT_RANGE, v);
                            }
                            return r;
                        }
                        start = s;
                        if let Ok(e) = e_str.trim().parse::<u64>() {
                            end = e.min(total_len - 1);
                        }
                        if end >= start {
                            is_partial = true;
                        }
                    }
                }
            }
        }
    }

    if start > 0 && file.seek(SeekFrom::Start(start)).await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    let content_len = if total_len == 0 { 0 } else { end - start + 1 };
    let stream = futures_util::stream::unfold(
        (file, content_len),
        |(mut f, rem)| async move {
            if rem == 0 {
                return None;
            }
            let to_read = (rem as usize).min(64 * 1024);
            let mut buf = vec![0u8; to_read];
            match f.read(&mut buf).await {
                Ok(0) => None,
                Ok(n) => {
                    buf.truncate(n);
                    Some((Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from(buf)), (f, rem - n as u64)))
                }
                Err(e) => Some((Err(e), (f, 0))),
            }
        },
    );

    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = if is_partial {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    if let Ok(v) = HeaderValue::from_str(&mime) {
        resp.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    if let Ok(v) = HeaderValue::from_str(&content_len.to_string()) {
        resp.headers_mut().insert(header::CONTENT_LENGTH, v);
    }
    resp.headers_mut()
        .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if is_partial {
        if let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total_len}")) {
            resp.headers_mut().insert(header::CONTENT_RANGE, v);
        }
    }
    if !inline {
        let disp = format!("attachment; filename=\"{}\"", safe.replace('"', "_"));
        if let Ok(v) = HeaderValue::from_str(&disp) {
            resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
        }
    }
    resp
}

async fn api_file_delete(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    AxumPath(filename): AxumPath<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let decoded = urlencoding::decode(&filename).map(|s| s.into_owned()).unwrap_or(filename);
    let safe = safe_filename(&decoded);
    let path = state.drop_dir().join(&safe);
    let deleted = if path.is_file() {
        std::fs::remove_file(&path).is_ok()
    } else {
        false
    };
    if deleted {
        let mut d = state.data.lock().unwrap();
        d.file_origins.remove(&safe);
    }
    let files = state.list_drop_files();
    state.broadcast_all(&json!({"type": "files_updated", "files": files}));
    Json(json!({"ok": true, "deleted": deleted, "files": files})).into_response()
}

async fn api_files_batch_delete(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let names: Vec<String> = body
        .get("names")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| safe_filename(s)))
                .collect()
        })
        .unwrap_or_default();

    let dir = state.drop_dir();
    let mut deleted_count = 0usize;
    let mut removed_names = Vec::new();
    for safe in names {
        let p = dir.join(&safe);
        if p.is_file() && std::fs::remove_file(&p).is_ok() {
            deleted_count += 1;
            removed_names.push(safe);
        }
    }
    if !removed_names.is_empty() {
        let mut d = state.data.lock().unwrap();
        for n in removed_names {
            d.file_origins.remove(&n);
        }
    }
    let files = state.list_drop_files();
    state.broadcast_all(&json!({"type": "files_updated", "files": files}));
    Json(json!({"ok": true, "deleted_count": deleted_count, "files": files})).into_response()
}

async fn api_files_prepare_zip(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let dir = state.drop_dir();
    let entries: Vec<(std::path::PathBuf, String)> = body
        .get("names")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str())
                .map(safe_filename)
                .filter_map(|safe| {
                    let p = dir.join(&safe);
                    if p.is_file() {
                        Some((p, safe))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    if entries.is_empty() {
        return (StatusCode::BAD_REQUEST, "No valid files selected").into_response();
    }

    let count = entries.len();
    let zip_id = gen_id();
    let dl_name = format!("WarpGate_{count}_files.zip");
    let tmp_path = std::env::temp_dir().join(format!("warpgate_sel_{zip_id}.zip"));
    let tmp_for_pack = tmp_path.clone();
    let pack_res = tokio::task::spawn_blocking(move || zip_pack::pack_files_to_zip(&entries, &tmp_for_pack)).await;
    let Ok(Ok(total_len)) = pack_res else {
        let _ = std::fs::remove_file(&tmp_path);
        return (StatusCode::INTERNAL_SERVER_ERROR, "Failed creating archive").into_response();
    };

    let now = now_unix();
    {
        let mut d = state.data.lock().unwrap();
        // Clean up any unclaimed archives older than 10 minutes
        d.pending_zips.retain(|_, (p, _, created)| {
            if now - *created > 600.0 {
                let _ = std::fs::remove_file(p);
                false
            } else {
                true
            }
        });
        d.pending_zips.insert(zip_id.clone(), (tmp_path, dl_name.clone(), now));
    }

    Json(json!({
        "ok": true,
        "id": zip_id,
        "filename": dl_name,
        "size": total_len
    }))
    .into_response()
}

async fn api_files_stream_zip(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    AxumPath(zip_id): AxumPath<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let entry = state.data.lock().unwrap().pending_zips.remove(&zip_id);
    let Some((tmp_path, dl_name, _)) = entry else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let Ok(file) = File::open(&tmp_path).await else {
        let _ = std::fs::remove_file(&tmp_path);
        return StatusCode::NOT_FOUND.into_response();
    };
    let total_len = file.metadata().await.map(|m| m.len()).unwrap_or(0);

    // Clean up temporary archive once the stream finishes or drops
    struct TempFileGuard(std::path::PathBuf);
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let guard = TempFileGuard(tmp_path);

    let stream = futures_util::stream::unfold((file, guard), |(mut f, g)| async move {
        let mut buf = vec![0u8; 64 * 1024];
        match f.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from(buf)), (f, g)))
            }
            Err(e) => Some((Err(e), (f, g))),
        }
    });

    let mut resp = Response::new(Body::from_stream(stream));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("application/zip"));
    if let Ok(v) = HeaderValue::from_str(&total_len.to_string()) {
        resp.headers_mut().insert(header::CONTENT_LENGTH, v);
    }
    let disp = format!("attachment; filename=\"{}\"", dl_name.replace('"', "_"));
    if let Ok(v) = HeaderValue::from_str(&disp) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    resp
}

async fn api_file_reveal(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let fname = body.get("filename").and_then(|v| v.as_str()).unwrap_or("");
    let target = if fname.is_empty() {
        state.drop_dir()
    } else {
        state.drop_dir().join(safe_filename(fname))
    };
    let ok = win_controls::reveal_in_explorer(&target);
    Json(json!({"ok": ok})).into_response()
}

// ==================== SCANNER & CAMERA SNAPSHOT ====================
async fn api_scan(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    bytes: axum::body::Bytes,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    if bytes.is_empty() {
        return (StatusCode::BAD_REQUEST, "Empty image").into_response();
    }
    let mode = q.get("mode").cloned().unwrap_or_else(|| "scan".to_string());
    let copy_clip = q.get("copy_clip").map(|v| v != "0").unwrap_or(true);
    let raw = bytes.to_vec();

    let Ok(Ok(enhanced)) = tokio::task::spawn_blocking(move || win_controls::enhance_document_image(&raw, &mode)).await else {
        return (StatusCode::BAD_REQUEST, "Invalid image").into_response();
    };

    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let final_name = state.unique_drop_name(&format!("Scan_{stamp}.jpg"));
    if tokio::fs::write(state.drop_dir().join(&final_name), &enhanced).await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    {
        let mut d = state.data.lock().unwrap();
        d.file_origins.insert(final_name.clone(), "phone".to_string());
    }
    let copied = if copy_clip {
        let copy_buf = enhanced.clone();
        tokio::task::spawn_blocking(move || win_controls::set_clipboard_image_bytes(&copy_buf))
            .await
            .unwrap_or(false)
    } else {
        false
    };
    let files = state.list_drop_files();
    state.broadcast_all(&json!({"type": "files_updated", "files": files, "uploaded": final_name, "origin": "phone"}));
    Json(json!({"ok": true, "name": final_name, "copied_to_clipboard": copied, "files": files})).into_response()
}

async fn api_cam_snapshot(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let frame = state.data.lock().unwrap().last_cam_frame.clone();
    if frame.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "No camera frame"}))).into_response();
    }
    let save_file = body.get("save").and_then(|v| v.as_bool()).unwrap_or(true);
    let copy_clip = body.get("copy").and_then(|v| v.as_bool()).unwrap_or(true);

    let mut name = String::new();
    if save_file {
        let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
        name = state.unique_drop_name(&format!("PhoneCam_{stamp}.jpg"));
        let _ = tokio::fs::write(state.drop_dir().join(&name), &frame).await;
        {
            let mut d = state.data.lock().unwrap();
            d.file_origins.insert(name.clone(), "phone".to_string());
        }
        state.broadcast_all(&json!({"type": "files_updated", "files": state.list_drop_files()}));
    }
    let copied = if copy_clip {
        tokio::task::spawn_blocking(move || win_controls::set_clipboard_image_bytes(&frame))
            .await
            .unwrap_or(false)
    } else {
        false
    };
    Json(json!({"ok": true, "name": name, "copied": copied})).into_response()
}

// ==================== CLIPBOARD & URL ====================
async fn api_clip_send(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    let ip = client_ip_str(addr);
    if let Err(e) = verify_http(&state, &ip, &headers, &q, true, true) {
        return e.into_response();
    }
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if text.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false}))).into_response();
    }
    let source = if is_localhost(&ip) { "pc" } else { "phone" };
    let device = if source == "pc" {
        state.hostname.clone()
    } else {
        let ua = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("");
        let d = state.data.lock().unwrap();
        d.device_names.get(&ip).cloned().unwrap_or_else(|| parse_device_name(ua, ""))
    };
    let item = state.add_clip(&text, source, &device);

    let should_copy = {
        let mut d = state.data.lock().unwrap();
        if source == "pc" || d.auto_copy_from_phone {
            d.last_pc_clip = text.clone();
            true
        } else {
            false
        }
    };
    let copied = if should_copy {
        let t_copy = text.clone();
        tokio::task::spawn_blocking(move || win_controls::set_clipboard_text(&t_copy))
            .await
            .unwrap_or(false)
    } else {
        false
    };
    state.broadcast_all(&json!({"type": "clip_added", "clip": item}));
    Json(json!({"ok": true, "clip": item, "copied_to_pc": copied})).into_response()
}

async fn api_clip_delete(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    AxumPath(clip_id): AxumPath<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let clips = {
        let mut d = state.data.lock().unwrap();
        d.clips.retain(|c| c.id != clip_id);
        d.clips.clone()
    };
    state.broadcast_all(&json!({"type": "clips_updated", "clips": clips}));
    Json(json!({"ok": true})).into_response()
}

async fn api_clip_copy_to_pc(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
    {
        let mut d = state.data.lock().unwrap();
        d.last_pc_clip = text.trim().to_string();
    }
    let ok = tokio::task::spawn_blocking(move || win_controls::set_clipboard_text(&text))
        .await
        .unwrap_or(false);
    Json(json!({"ok": ok})).into_response()
}

async fn api_open_url(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let url = body.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
    match tokio::task::spawn_blocking(move || win_controls::open_url_on_pc(&url)).await {
        Ok(Ok(u)) => Json(json!({"ok": true, "url": u})).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": e}))).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

// ==================== STREAM DECK MACROS ====================
async fn api_macros_list(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let macros = state.data.lock().unwrap().macros.clone();
    Json(json!({"macros": macros})).into_response()
}

async fn api_macros_add(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = require_local(&client_ip_str(addr)) {
        return e.into_response();
    }
    let label: String = body.get("label").and_then(|v| v.as_str()).unwrap_or("").trim().chars().take(28).collect();
    let kind = body.get("kind").and_then(|v| v.as_str()).unwrap_or("hotkey").trim().to_string();
    let value = body.get("value").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let color = body.get("color").and_then(|v| v.as_str()).unwrap_or("#5865f2").trim().to_string();
    if label.is_empty() || value.is_empty() {
        return (StatusCode::BAD_REQUEST, "Label and value required").into_response();
    }
    let macro_btn = MacroButton { id: format!("m_{}", gen_id()), label, kind, value, color };
    let macros = {
        let mut d = state.data.lock().unwrap();
        d.macros.push(macro_btn.clone());
        state.save_macros(&d.macros);
        d.macros.clone()
    };
    state.broadcast_all(&json!({"type": "macros_updated", "macros": macros}));
    Json(json!({"ok": true, "macro": macro_btn, "macros": macros})).into_response()
}

async fn api_macros_update(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    AxumPath(macro_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = require_local(&client_ip_str(addr)) {
        return e.into_response();
    }
    let (updated, macros) = {
        let mut d = state.data.lock().unwrap();
        let Some(m) = d.macros.iter_mut().find(|x| x.id == macro_id) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if let Some(v) = body.get("label").and_then(|x| x.as_str()) {
            let s: String = v.trim().chars().take(28).collect();
            if !s.is_empty() { m.label = s; }
        }
        if let Some(v) = body.get("kind").and_then(|x| x.as_str()) {
            m.kind = v.trim().to_string();
        }
        if let Some(v) = body.get("value").and_then(|x| x.as_str()) {
            if !v.trim().is_empty() { m.value = v.trim().to_string(); }
        }
        if let Some(v) = body.get("color").and_then(|x| x.as_str()) {
            m.color = v.trim().to_string();
        }
        let cloned = m.clone();
        state.save_macros(&d.macros);
        (cloned, d.macros.clone())
    };
    state.broadcast_all(&json!({"type": "macros_updated", "macros": macros}));
    Json(json!({"ok": true, "macro": updated, "macros": macros})).into_response()
}

async fn api_macros_delete(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    AxumPath(macro_id): AxumPath<String>,
) -> Response {
    if let Err(e) = require_local(&client_ip_str(addr)) {
        return e.into_response();
    }
    let macros = {
        let mut d = state.data.lock().unwrap();
        d.macros.retain(|x| x.id != macro_id);
        state.save_macros(&d.macros);
        d.macros.clone()
    };
    state.broadcast_all(&json!({"type": "macros_updated", "macros": macros}));
    Json(json!({"ok": true, "macros": macros})).into_response()
}

async fn api_macros_run(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    AxumPath(macro_id): AxumPath<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let maybe = state.data.lock().unwrap().macros.iter().find(|x| x.id == macro_id).cloned();
    let Some(m) = maybe else {
        return StatusCode::NOT_FOUND.into_response();
    };

    if m.kind == "action" && m.value == "screenshot_save" {
        if let Ok(Ok((jpg, _))) = tokio::task::spawn_blocking(|| win_controls::capture_monitor_jpeg(0, 1920, 88)).await {
            let fname = state.unique_drop_name(&format!("Screen_{}.jpg", chrono::Local::now().format("%Y%m%d_%H%M%S")));
            let _ = tokio::fs::write(state.drop_dir().join(&fname), &jpg).await;
            {
                let mut d = state.data.lock().unwrap();
                d.file_origins.insert(fname.clone(), "pc".to_string());
            }
            let jpg_c = jpg.clone();
            let _ = tokio::task::spawn_blocking(move || win_controls::set_clipboard_image_bytes(&jpg_c)).await;
            state.broadcast_all(&json!({"type": "files_updated", "files": state.list_drop_files()}));
            return Json(json!({"ok": true, "file": fname})).into_response();
        }
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    let kind = m.kind.clone();
    let val = m.value.clone();
    let res = tokio::task::spawn_blocking(move || match kind.as_str() {
        "hotkey" => win_controls::press_hotkey_string(&val),
        "url" => win_controls::open_url_on_pc(&val).map(|_| ()),
        "app" => win_controls::launch_app_on_pc(&val),
        "action" => win_controls::execute_remote_action(&val),
        _ => Err("Unsupported kind".to_string()),
    })
    .await;

    match res {
        Ok(Ok(())) => Json(json!({"ok": true})).into_response(),
        Ok(Err(e)) => Json(json!({"ok": false, "error": e})).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

// ==================== POWER & TIMER ====================
async fn api_timer_get(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let st = AppState::timer_status_locked(&state.data.lock().unwrap());
    Json(st).into_response()
}

async fn api_timer_set(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let minutes = body.get("minutes").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let mode = body.get("mode").and_then(|v| v.as_str()).unwrap_or("sleep").to_lowercase();
    if !matches!(mode.as_str(), "sleep" | "shutdown" | "lock") {
        return (StatusCode::BAD_REQUEST, "Invalid mode").into_response();
    }
    let st = {
        let mut d = state.data.lock().unwrap();
        if minutes <= 0.0 {
            d.timer_end = 0.0;
            d.timer_mode.clear();
        } else {
            d.timer_end = now_unix() + minutes * 60.0;
            d.timer_mode = mode;
        }
        AppState::timer_status_locked(&d)
    };
    state.broadcast_all(&json!({"type": "timer_updated", "timer": st}));
    Json(st).into_response()
}

async fn api_timer_cancel(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let st = {
        let mut d = state.data.lock().unwrap();
        d.timer_end = 0.0;
        d.timer_mode.clear();
        AppState::timer_status_locked(&d)
    };
    state.broadcast_all(&json!({"type": "timer_updated", "timer": st}));
    Json(st).into_response()
}

async fn api_power_now(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let mode = body.get("mode").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
    if !matches!(mode.as_str(), "sleep" | "shutdown" | "lock") {
        return (StatusCode::BAD_REQUEST, "Invalid mode").into_response();
    }
    let _ = tokio::task::spawn_blocking(move || win_controls::execute_power_action(&mode)).await;
    Json(json!({"ok": true})).into_response()
}

// ==================== MIXER, DEVICES & REMOTE ====================
async fn api_mixer_get(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let sessions = tokio::task::spawn_blocking(audio_mixer::get_mixer_sessions)
        .await
        .unwrap_or_default();
    Json(json!({"sessions": sessions})).into_response()
}

async fn api_mixer_set(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let sid = body.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let vol = body.get("volume").and_then(|v| v.as_i64()).map(|n| n as i32);
    let muted = body.get("muted").and_then(|v| v.as_bool());
    let ok = tokio::task::spawn_blocking(move || audio_mixer::set_session_volume(&sid, vol, muted))
        .await
        .unwrap_or(false);
    Json(json!({"ok": ok})).into_response()
}

async fn api_device_rename(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    let req_ip = client_ip_str(addr);
    if let Err(e) = verify_http(&state, &req_ip, &headers, &q, true, true) {
        return e.into_response();
    }
    let target_ip = body.get("ip").and_then(|v| v.as_str()).unwrap_or(&req_ip).trim().to_string();
    let name: String = body.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().chars().take(32).collect();
    let (phones, cam_update) = {
        let mut d = state.data.lock().unwrap();
        if name.is_empty() {
            d.device_names.remove(&target_ip);
        } else {
            d.device_names.insert(target_ip.clone(), name.clone());
        }
        state.save_device_names(&d.device_names);
        let cam_upd = if d.cam_live && d.cam_owner_ip == target_ip {
            if !name.is_empty() { d.cam_owner_name = name.clone(); }
            Some((d.cam_owner_name.clone(), d.cam_owner_ip.clone()))
        } else {
            None
        };
        (AppState::connected_phones_locked(&d), cam_upd)
    };
    if let Some((oname, oip)) = cam_update {
        state.broadcast_desktop(&json!({"type": "cam_status", "live": true, "owner_name": oname, "owner_ip": oip}));
    }
    state.broadcast_desktop(&json!({"type": "phones_updated", "phones": phones}));
    state.notify_shell_sync();
    Json(json!({"ok": true, "ip": target_ip, "name": name})).into_response()
}

async fn api_device_approve(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = require_local(&client_ip_str(addr)) {
        return e.into_response();
    }
    let ip = body.get("ip").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if ip.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let (pending, phones) = {
        let mut d = state.data.lock().unwrap();
        d.denied_ips.remove(&ip);
        d.trusted_ips.insert(ip.clone());
        state.save_trusted_ips(&d.trusted_ips);
        if let Some(mut p) = d.pending_approvals.remove(&ip) {
            p.decision = "allow".to_string();
            p.notify.notify_waiters();
        }
        (AppState::pending_list_locked(&d), AppState::connected_phones_locked(&d))
    };
    state.broadcast_desktop(&json!({"type": "pending_updated", "pending": pending}));
    state.broadcast_desktop(&json!({"type": "phones_updated", "phones": phones}));
    Json(json!({"ok": true, "ip": ip})).into_response()
}

async fn api_device_deny(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = require_local(&client_ip_str(addr)) {
        return e.into_response();
    }
    let ip = body.get("ip").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let (pending, phones) = {
        let mut d = state.data.lock().unwrap();
        d.trusted_ips.remove(&ip);
        state.save_trusted_ips(&d.trusted_ips);
        d.denied_ips.insert(ip.clone());
        if let Some(mut p) = d.pending_approvals.remove(&ip) {
            p.decision = "deny".to_string();
            p.notify.notify_waiters();
        }
        (AppState::pending_list_locked(&d), AppState::connected_phones_locked(&d))
    };
    let _ = state.kick_tx.send(ip.clone());
    state.broadcast_desktop(&json!({"type": "pending_updated", "pending": pending}));
    state.broadcast_desktop(&json!({"type": "phones_updated", "phones": phones}));
    Json(json!({"ok": true, "ip": ip})).into_response()
}

async fn api_device_revoke(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = require_local(&client_ip_str(addr)) {
        return e.into_response();
    }
    let ip = body.get("ip").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let phones = {
        let mut d = state.data.lock().unwrap();
        d.trusted_ips.remove(&ip);
        d.denied_ips.remove(&ip);
        state.save_trusted_ips(&d.trusted_ips);
        AppState::connected_phones_locked(&d)
    };
    let _ = state.kick_tx.send(ip.clone());
    state.broadcast_desktop(&json!({"type": "phones_updated", "phones": phones}));
    state.notify_shell_sync();
    Json(json!({"ok": true, "ip": ip})).into_response()
}

async fn api_monitors(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    Json(json!({"monitors": win_controls::list_monitors()})).into_response()
}

async fn api_remote_action(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let act = body.get("action").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let res = tokio::task::spawn_blocking(move || win_controls::execute_remote_action(&act)).await;
    match res {
        Ok(Ok(())) => Json(json!({"ok": true})).into_response(),
        Ok(Err(e)) => Json(json!({"ok": false, "error": e})).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn api_remote_type(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let enter = body.get("enter").and_then(|v| v.as_bool()).unwrap_or(false);
    let _ = tokio::task::spawn_blocking(move || {
        win_controls::type_unicode_text(&text);
        if enter {
            let _ = win_controls::execute_remote_action("enter");
        }
    })
    .await;
    Json(json!({"ok": true})).into_response()
}

async fn api_remote_screenshot(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = verify_http(&state, &client_ip_str(addr), &headers, &q, true, true) {
        return e.into_response();
    }
    let mon = q.get("monitor").and_then(|s| s.parse().ok()).unwrap_or(0usize);
    match tokio::task::spawn_blocking(move || win_controls::capture_monitor_jpeg(mon, 1440, 78)).await {
        Ok(Ok((jpg, _))) => (
            [(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "no-store")],
            jpg,
        )
            .into_response(),
        _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

// ==================== WEBSOCKETS ====================
async fn ws_desktop_handler(
    ws: WebSocketUpgrade,
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if !is_localhost(&client_ip_str(addr)) {
        return StatusCode::FORBIDDEN.into_response();
    }
    ws.on_upgrade(move |socket| handle_ws_desktop(socket, state))
}

async fn handle_ws_desktop(mut socket: WebSocket, state: Shared) {
    let init = json!({"type": "state", "data": state.summary_json()}).to_string();
    if socket.send(Message::Text(init)).await.is_err() {
        return;
    }
    let mut rx = state.desktop_tx.subscribe();
    loop {
        tokio::select! {
            msg = rx.recv() => {
                match msg {
                    Ok(txt) => {
                        if socket.send(Message::Text(txt)).await.is_err() { break; }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }
}

async fn ws_phone_handler(
    ws: WebSocketUpgrade,
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let ip = client_ip_str(addr);
    let token = q.get("token").cloned().unwrap_or_default();
    let ua = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let ch_model = headers.get("sec-ch-ua-model").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let ch_plat = headers.get("sec-ch-ua-platform").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();

    ws.on_upgrade(move |socket| handle_ws_phone(socket, state, ip, token, ua, ch_model, ch_plat))
}

async fn handle_ws_phone(
    mut socket: WebSocket,
    state: Shared,
    ip: String,
    token: String,
    ua: String,
    ch_model: String,
    ch_plat: String,
) {
    let code = ws_verify_phone(&state, &ip, &token, false);
    if code != 0 {
        let _ = socket
            .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                code,
                reason: "Unauthorized".into(),
            })))
            .await;
        return;
    }

    let init_name = parse_device_name(&ua, &ch_model);
    let init_os = parse_device_os(&ua, &ch_plat);

    // First-time PC approval flow
    let trusted_now = {
        let d = state.data.lock().unwrap();
        AppState::is_trusted_locked(&d, &ip)
    };
    if !trusted_now {
        let notify = {
            let mut d = state.data.lock().unwrap();
            let display_name = d.device_names.get(&ip).cloned().unwrap_or_else(|| init_name.clone());
            let entry = d.pending_approvals.entry(ip.clone()).or_insert_with(|| PendingApproval {
                ip: ip.clone(),
                name: display_name,
                os: init_os.clone(),
                time: now_clock_str(),
                notify: Arc::new(Notify::new()),
                decision: String::new(),
            });
            let n = entry.notify.clone();
            let pending = AppState::pending_list_locked(&d);
            state.broadcast_desktop(&json!({"type": "pending_updated", "pending": pending}));
            n
        };

        let _ = socket
            .send(Message::Text(
                json!({"type": "pending_approval", "ip": ip, "hostname": state.hostname}).to_string(),
            ))
            .await;

        let mut disconnected = false;
        loop {
            tokio::select! {
                _ = notify.notified() => break,
                incoming = socket.recv() => {
                    match incoming {
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                            disconnected = true;
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
        if disconnected {
            let pending = {
                let mut d = state.data.lock().unwrap();
                d.pending_approvals.remove(&ip);
                AppState::pending_list_locked(&d)
            };
            state.broadcast_desktop(&json!({"type": "pending_updated", "pending": pending}));
            return;
        }
        let approved = AppState::is_trusted_locked(&state.data.lock().unwrap(), &ip);
        if !approved {
            let _ = socket.send(Message::Text(json!({"type": "denied"}).to_string())).await;
            let _ = socket
                .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                    code: 4403,
                    reason: "Denied".into(),
                })))
                .await;
            return;
        }
    }

    let conn_id = gen_id();
    {
        let mut d = state.data.lock().unwrap();
        d.phone_conns.insert(
            conn_id.clone(),
            RawPhoneConn {
                conn_id: conn_id.clone(),
                ip: ip.clone(),
                name: init_name.clone(),
                os: init_os.clone(),
                connected_at: now_clock_str(),
            },
        );
        state.broadcast_desktop(&json!({"type": "phones_updated", "phones": AppState::connected_phones_locked(&d)}));
    }
    state.notify_shell_sync();

    let mixer = tokio::task::spawn_blocking(audio_mixer::get_mixer_sessions)
        .await
        .unwrap_or_default();
    let files = state.list_drop_files();
    let mons = win_controls::list_monitors();
    let init_payload = {
        let d = state.data.lock().unwrap();
        let mut sys = System::new();
        sys.refresh_memory();
        let ram = if sys.total_memory() > 0 {
            (sys.used_memory() as f64 / sys.total_memory() as f64 * 100.0).round()
        } else {
            0.0
        };
        json!({
            "type": "init",
            "hostname": state.hostname,
            "https_port": if d.https_ready { HTTPS_PORT } else { 0 },
            "device": {
                "ip": ip,
                "name": d.device_names.get(&ip).cloned().unwrap_or(init_name),
                "os": init_os,
            },
            "monitors": mons,
            "files": files,
            "clips": d.clips,
            "macros": d.macros,
            "mixer": mixer,
            "timer": AppState::timer_status_locked(&d),
            "vitals": {"cpu": 0, "ram": ram},
        })
    };
    if socket.send(Message::Text(init_payload.to_string())).await.is_err() {
        let mut d = state.data.lock().unwrap();
        d.phone_conns.remove(&conn_id);
        state.broadcast_desktop(&json!({"type": "phones_updated", "phones": AppState::connected_phones_locked(&d)}));
        return;
    }

    let mut phone_rx = state.phone_tx.subscribe();
    let mut kick_rx = state.kick_tx.subscribe();
    let mut held_buttons: Vec<String> = Vec::new();

    loop {
        tokio::select! {
            kicked = kick_rx.recv() => {
                if let Ok(k_ip) = kicked {
                    if k_ip == ip {
                        let _ = socket.send(Message::Close(Some(axum::extract::ws::CloseFrame { code: 4403, reason: "Revoked".into() }))).await;
                        break;
                    }
                }
            }
            bcast = phone_rx.recv() => {
                match bcast {
                    Ok(txt) => {
                        if socket.send(Message::Text(txt)).await.is_err() { break; }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                            match v.get("type").and_then(|x| x.as_str()).unwrap_or("") {
                                "mouse_move" => {
                                    let dx = v.get("dx").and_then(|x| x.as_i64()).unwrap_or(0) as i32;
                                    let dy = v.get("dy").and_then(|x| x.as_i64()).unwrap_or(0) as i32;
                                    win_controls::move_mouse_relative(dx, dy);
                                }
                                "mouse_down" => {
                                    let btn = v.get("button").and_then(|x| x.as_str()).unwrap_or("left").to_string();
                                    if !held_buttons.contains(&btn) { held_buttons.push(btn.clone()); }
                                    win_controls::mouse_down(&btn);
                                }
                                "mouse_up" => {
                                    let btn = v.get("button").and_then(|x| x.as_str()).unwrap_or("left").to_string();
                                    held_buttons.retain(|b| b != &btn);
                                    win_controls::mouse_up(&btn);
                                }
                                "mouse_click" => {
                                    let btn = v.get("button").and_then(|x| x.as_str()).unwrap_or("left").to_string();
                                    let dbl = v.get("double").and_then(|x| x.as_bool()).unwrap_or(false);
                                    tokio::task::spawn_blocking(move || win_controls::mouse_click(&btn, dbl));
                                }
                                "mouse_scroll" => {
                                    let delta = v.get("delta").and_then(|x| x.as_i64()).unwrap_or(0) as i32;
                                    win_controls::mouse_scroll(delta);
                                }
                                "action" => {
                                    let act = v.get("action").and_then(|x| x.as_str()).unwrap_or("").to_string();
                                    tokio::task::spawn_blocking(move || { let _ = win_controls::execute_remote_action(&act); });
                                }
                                "mixer_set" => {
                                    let sid = v.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                                    let vol = v.get("volume").and_then(|x| x.as_i64()).map(|n| n as i32);
                                    let muted = v.get("muted").and_then(|x| x.as_bool());
                                    tokio::task::spawn_blocking(move || { audio_mixer::set_session_volume(&sid, vol, muted); });
                                }
                                "device_info" => {
                                    let model = prettify_model(v.get("model").and_then(|x| x.as_str()).unwrap_or(""));
                                    let custom: String = v.get("custom_name").and_then(|x| x.as_str()).unwrap_or("").trim().chars().take(32).collect();
                                    let os_v = v.get("os").and_then(|x| x.as_str()).unwrap_or("").to_lowercase();
                                    let phones = {
                                        let mut d = state.data.lock().unwrap();
                                        if let Some(c) = d.phone_conns.get_mut(&conn_id) {
                                            if matches!(os_v.as_str(), "android" | "apple" | "windows" | "other") {
                                                c.os = os_v;
                                            }
                                            if !model.is_empty() {
                                                c.name = model;
                                            }
                                        }
                                        if !custom.is_empty() {
                                            d.device_names.insert(ip.clone(), custom);
                                            state.save_device_names(&d.device_names);
                                        }
                                        AppState::connected_phones_locked(&d)
                                    };
                                    state.broadcast_desktop(&json!({"type": "phones_updated", "phones": phones}));
                                    state.notify_shell_sync();
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }

    for btn in held_buttons {
        win_controls::mouse_up(&btn);
    }
    let phones = {
        let mut d = state.data.lock().unwrap();
        d.phone_conns.remove(&conn_id);
        AppState::connected_phones_locked(&d)
    };
    state.broadcast_desktop(&json!({"type": "phones_updated", "phones": phones}));
    state.notify_shell_sync();
}

async fn ws_screen_handler(
    ws: WebSocketUpgrade,
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let ip = client_ip_str(addr);
    let token = q.get("token").cloned().unwrap_or_default();
    let monitor = q.get("monitor").and_then(|s| s.parse().ok()).unwrap_or(0usize);
    let fps = q.get("fps").and_then(|s| s.parse::<u64>().ok()).unwrap_or(10).clamp(2, 18);
    let quality = q.get("quality").and_then(|s| s.parse::<u8>().ok()).unwrap_or(58).clamp(30, 88);
    ws.on_upgrade(move |socket| handle_ws_screen(socket, state, ip, token, monitor, fps, quality))
}

async fn handle_ws_screen(
    mut socket: WebSocket,
    state: Shared,
    ip: String,
    token: String,
    mut monitor: usize,
    fps: u64,
    mut quality: u8,
) {
    let code = ws_verify_phone(&state, &ip, &token, true);
    if code != 0 {
        let _ = socket.send(Message::Close(Some(axum::extract::ws::CloseFrame { code, reason: "Unauthorized".into() }))).await;
        return;
    }

    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut kick_rx = state.kick_tx.subscribe();
    let mon_arc = Arc::new(std::sync::atomic::AtomicUsize::new(monitor));
    let qual_arc = Arc::new(std::sync::atomic::AtomicU8::new(quality));
    let stop = CancellationToken::new();

    let mon_c = mon_arc.clone();
    let qual_c = qual_arc.clone();
    let stop_c = stop.clone();

    let sender = tokio::spawn(async move {
        let frame_interval = Duration::from_millis(1000 / fps);
        loop {
            if stop_c.is_cancelled() {
                break;
            }
            let t0 = std::time::Instant::now();
            let m = mon_c.load(std::sync::atomic::Ordering::Relaxed);
            let q = qual_c.load(std::sync::atomic::Ordering::Relaxed);
            if let Ok(Ok((jpg, _))) = tokio::task::spawn_blocking(move || win_controls::capture_monitor_jpeg(m, 1100, q)).await {
                if ws_tx.send(Message::Binary(jpg)).await.is_err() {
                    break;
                }
            }
            let elapsed = t0.elapsed();
            let wait = frame_interval.saturating_sub(elapsed).max(Duration::from_millis(15));
            tokio::select! {
                _ = stop_c.cancelled() => break,
                _ = tokio::time::sleep(wait) => {}
            }
        }
    });

    let mut held = false;
    loop {
        tokio::select! {
            kicked = kick_rx.recv() => {
                if let Ok(k_ip) = kicked {
                    if k_ip == ip { break; }
                }
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                            match v.get("type").and_then(|x| x.as_str()).unwrap_or("") {
                                "set_monitor" => {
                                    monitor = v.get("monitor").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                                    mon_arc.store(monitor, std::sync::atomic::Ordering::Relaxed);
                                }
                                "set_quality" => {
                                    quality = (v.get("quality").and_then(|x| x.as_u64()).unwrap_or(58) as u8).clamp(30, 85);
                                    qual_arc.store(quality, std::sync::atomic::Ordering::Relaxed);
                                }
                                "abs_move" => {
                                    if let (Some(nx), Some(ny)) = (v.get("nx").and_then(|x| x.as_f64()), v.get("ny").and_then(|x| x.as_f64())) {
                                        win_controls::move_mouse_absolute(nx, ny, monitor);
                                    }
                                }
                                "abs_down" => {
                                    if let (Some(nx), Some(ny)) = (v.get("nx").and_then(|x| x.as_f64()), v.get("ny").and_then(|x| x.as_f64())) {
                                        let btn = v.get("button").and_then(|x| x.as_str()).unwrap_or("left");
                                        win_controls::move_mouse_absolute(nx, ny, monitor);
                                        win_controls::mouse_down(btn);
                                        held = true;
                                    }
                                }
                                "abs_up" => {
                                    if let (Some(nx), Some(ny)) = (v.get("nx").and_then(|x| x.as_f64()), v.get("ny").and_then(|x| x.as_f64())) {
                                        win_controls::move_mouse_absolute(nx, ny, monitor);
                                    }
                                    let btn = v.get("button").and_then(|x| x.as_str()).unwrap_or("left");
                                    win_controls::mouse_up(btn);
                                    held = false;
                                }
                                "abs_click" => {
                                    if let (Some(nx), Some(ny)) = (v.get("nx").and_then(|x| x.as_f64()), v.get("ny").and_then(|x| x.as_f64())) {
                                        let btn = v.get("button").and_then(|x| x.as_str()).unwrap_or("left").to_string();
                                        let dbl = v.get("double").and_then(|x| x.as_bool()).unwrap_or(false);
                                        tokio::task::spawn_blocking(move || {
                                            win_controls::move_mouse_absolute(nx, ny, monitor);
                                            win_controls::mouse_click(&btn, dbl);
                                        });
                                    }
                                }
                                "scroll" => {
                                    let delta = v.get("delta").and_then(|x| x.as_i64()).unwrap_or(0) as i32;
                                    win_controls::mouse_scroll(delta);
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }

    stop.cancel();
    let _ = sender.await;
    if held {
        win_controls::mouse_up("left");
    }
}

async fn ws_audio_handler(
    ws: WebSocketUpgrade,
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let ip = client_ip_str(addr);
    let token = q.get("token").cloned().unwrap_or_default();
    ws.on_upgrade(move |socket| handle_ws_audio(socket, state, ip, token))
}

async fn handle_ws_audio(mut socket: WebSocket, state: Shared, ip: String, token: String) {
    let code = ws_verify_phone(&state, &ip, &token, true);
    if code != 0 {
        let _ = socket.send(Message::Close(Some(axum::extract::ws::CloseFrame { code, reason: "Unauthorized".into() }))).await;
        return;
    }

    let mut sub = state.audio_streamer.subscribe();
    let mut kick_rx = state.kick_tx.subscribe();
    tokio::time::sleep(Duration::from_millis(160)).await;

    let rate = state.audio_streamer.sample_rate.load(std::sync::atomic::Ordering::Relaxed);
    let ch = state.audio_streamer.channels.load(std::sync::atomic::Ordering::Relaxed);
    let err = state.audio_streamer.last_error.lock().map(|s| s.clone()).unwrap_or_default();
    let cfg = json!({
        "type": "audio_config",
        "sampleRate": rate,
        "channels": ch,
        "error": err,
    });
    if socket.send(Message::Text(cfg.to_string())).await.is_err() {
        return;
    }

    loop {
        tokio::select! {
            kicked = kick_rx.recv() => {
                if let Ok(k_ip) = kicked {
                    if k_ip == ip { break; }
                }
            }
            pkt = tokio::time::timeout(Duration::from_millis(2500), sub.rx.recv()) => {
                match pkt {
                    Ok(Ok(pcm)) => {
                        if socket.send(Message::Binary(pcm)).await.is_err() { break; }
                    }
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                    Ok(Err(_)) => break,
                    Err(_) => {
                        if socket.send(Message::Text(json!({"type": "ping"}).to_string())).await.is_err() { break; }
                    }
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }
}

async fn ws_cam_in_handler(
    ws: WebSocketUpgrade,
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let ip = client_ip_str(addr);
    let token = q.get("token").cloned().unwrap_or_default();
    let ua = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let ch_model = headers.get("sec-ch-ua-model").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    ws.on_upgrade(move |socket| handle_ws_cam_in(socket, state, ip, token, ua, ch_model))
}

async fn handle_ws_cam_in(
    mut socket: WebSocket,
    state: Shared,
    ip: String,
    token: String,
    ua: String,
    ch_model: String,
) {
    let code = ws_verify_phone(&state, &ip, &token, true);
    if code != 0 {
        let _ = socket.send(Message::Close(Some(axum::extract::ws::CloseFrame { code, reason: "Unauthorized".into() }))).await;
        return;
    }

    let (owner_name, phones) = {
        let mut d = state.data.lock().unwrap();
        let mut name = d.device_names.get(&ip).cloned().unwrap_or_else(|| parse_device_name(&ua, &ch_model));
        for p in AppState::connected_phones_locked(&d) {
            if p.ip == ip {
                name = p.name;
                break;
            }
        }
        d.cam_live = true;
        d.cam_owner_ip = ip.clone();
        d.cam_owner_name = name.clone();
        (name, AppState::connected_phones_locked(&d))
    };
    state.broadcast_desktop(&json!({"type": "cam_status", "live": true, "owner_name": owner_name, "owner_ip": ip}));
    state.broadcast_desktop(&json!({"type": "phones_updated", "phones": phones}));
    state.notify_shell_sync();

    let mut kick_rx = state.kick_tx.subscribe();
    loop {
        tokio::select! {
            kicked = kick_rx.recv() => {
                if let Ok(k_ip) = kicked {
                    if k_ip == ip { break; }
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Binary(frame))) => {
                        if !frame.is_empty() {
                            state.data.lock().unwrap().last_cam_frame = frame.clone();
                            let _ = state.cam_tx.send(frame);
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }

    let phones = {
        let mut d = state.data.lock().unwrap();
        d.cam_live = false;
        d.cam_owner_ip.clear();
        d.cam_owner_name.clear();
        AppState::connected_phones_locked(&d)
    };
    state.broadcast_desktop(&json!({"type": "cam_status", "live": false, "owner_name": "", "owner_ip": ""}));
    state.broadcast_desktop(&json!({"type": "phones_updated", "phones": phones}));
    state.notify_shell_sync();
}

async fn ws_cam_out_handler(
    ws: WebSocketUpgrade,
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if !is_localhost(&client_ip_str(addr)) {
        return StatusCode::FORBIDDEN.into_response();
    }
    ws.on_upgrade(move |socket| handle_ws_cam_out(socket, state))
}

async fn handle_ws_cam_out(mut socket: WebSocket, state: Shared) {
    let initial = {
        let d = state.data.lock().unwrap();
        if d.cam_live && !d.last_cam_frame.is_empty() {
            Some(d.last_cam_frame.clone())
        } else {
            None
        }
    };
    if let Some(frame) = initial {
        if socket.send(Message::Binary(frame)).await.is_err() {
            return;
        }
    }
    let mut rx = state.cam_tx.subscribe();
    loop {
        tokio::select! {
            frame = rx.recv() => {
                match frame {
                    Ok(bytes) => {
                        if socket.send(Message::Binary(bytes)).await.is_err() { break; }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }
}

// ==================== ROUTER & SERVER LIFECYCLE ====================
fn build_router(state: Shared) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    Router::new()
        .route("/", get(root_page))
        .route("/phone", get(phone_page))
        .route("/manifest.json", get(manifest_json))
        .route("/icon-192.png", get(icon_192))
        .route("/icon-512.png", get(icon_512))
        .route("/api/info", get(api_info))
        .route("/api/rotate-pin", post(api_rotate_pin))
        .route("/api/settings", post(api_settings))
        .route("/api/settings/drop-dir", post(api_settings_drop_dir))
        .route("/api/qr.svg", get(api_qr_svg))
        .route("/api/ca.crt", get(api_ca_crt))
        .route("/api/files/upload", post(api_file_upload).layer(DefaultBodyLimit::disable()))
        .route("/api/files/download/:filename", get(api_file_download))
        .route("/api/files/batch-delete", post(api_files_batch_delete))
        .route("/api/files/prepare-zip", post(api_files_prepare_zip))
        .route("/api/files/zip/:id", get(api_files_stream_zip))
        .route("/api/files/:filename", delete(api_file_delete))
        .route("/api/files/reveal", post(api_file_reveal))
        .route("/api/scan", post(api_scan).layer(DefaultBodyLimit::max(25 * 1024 * 1024)))
        .route("/api/cam/snapshot", post(api_cam_snapshot))
        .route("/api/clips/send", post(api_clip_send))
        .route("/api/clips/:id", delete(api_clip_delete))
        .route("/api/clips/copy-to-pc", post(api_clip_copy_to_pc))
        .route("/api/open-url", post(api_open_url))
        .route("/api/macros", get(api_macros_list).post(api_macros_add))
        .route("/api/macros/:id", put(api_macros_update).delete(api_macros_delete))
        .route("/api/macros/:id/run", post(api_macros_run))
        .route("/api/timer", get(api_timer_get).post(api_timer_set).delete(api_timer_cancel))
        .route("/api/power/now", post(api_power_now))
        .route("/api/monitors", get(api_monitors))
        .route("/api/remote/action", post(api_remote_action))
        .route("/api/remote/type", post(api_remote_type))
        .route("/api/remote/screenshot", get(api_remote_screenshot))
        .route("/api/mixer", get(api_mixer_get))
        .route("/api/mixer/set", post(api_mixer_set))
        .route("/api/devices/rename", post(api_device_rename))
        .route("/api/devices/approve", post(api_device_approve))
        .route("/api/devices/deny", post(api_device_deny))
        .route("/api/devices/revoke", post(api_device_revoke))
        .route("/ws/desktop", get(ws_desktop_handler))
        .route("/ws/phone", get(ws_phone_handler))
        .route("/ws/screen", get(ws_screen_handler))
        .route("/ws/audio", get(ws_audio_handler))
        .route("/ws/cam-in", get(ws_cam_in_handler))
        .route("/ws/cam-out", get(ws_cam_out_handler))
        .layer(middleware::from_fn(lan_only_mw))
        .layer(cors)
        .with_state(state)
}

pub fn spawn_background_watchers(state: Shared) {
    // 1. Clipboard watcher
    let s1 = state.clone();
    tokio::spawn(async move {
        if let Ok(Some(init)) = tokio::task::spawn_blocking(win_controls::get_clipboard_text).await {
            s1.data.lock().unwrap().last_pc_clip = init.trim().to_string();
        }
        loop {
            tokio::time::sleep(Duration::from_millis(900)).await;
            let enabled = s1.data.lock().unwrap().auto_sync_pc_clip;
            if !enabled {
                continue;
            }
            if let Ok(Some(cur)) = tokio::task::spawn_blocking(win_controls::get_clipboard_text).await {
                let trimmed = cur.trim().to_string();
                if !trimmed.is_empty() && trimmed.len() <= 12000 {
                    let changed = {
                        let mut d = s1.data.lock().unwrap();
                        if trimmed != d.last_pc_clip {
                            d.last_pc_clip = trimmed.clone();
                            true
                        } else {
                            false
                        }
                    };
                    if changed {
                        let item = s1.add_clip(&trimmed, "pc", &s1.hostname);
                        s1.broadcast_all(&json!({"type": "clip_added", "clip": item}));
                    }
                }
            }
        }
    });

    // 2. Folder watcher (syncs manual Explorer adds/deletes)
    let s2 = state.clone();
    tokio::spawn(async move {
        let mut last_sig: Vec<(String, u64)> = s2
            .list_drop_files()
            .into_iter()
            .map(|f| (f.name, f.size))
            .collect();
        loop {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let cur = s2.list_drop_files();
            let sig: Vec<(String, u64)> = cur.iter().map(|f| (f.name.clone(), f.size)).collect();
            if sig != last_sig {
                last_sig = sig;
                s2.broadcast_all(&json!({"type": "files_updated", "files": cur}));
            }
        }
    });

    // 3. PC Vitals loop (for connected phones)
    let s3 = state.clone();
    tokio::spawn(async move {
        let mut sys = System::new_all();
        loop {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let has_phones = !s3.data.lock().unwrap().phone_conns.is_empty();
            if !has_phones {
                continue;
            }
            sys.refresh_cpu_usage();
            sys.refresh_memory();
            let cpu = sys.global_cpu_usage().round();
            let ram = if sys.total_memory() > 0 {
                (sys.used_memory() as f64 / sys.total_memory() as f64 * 100.0).round()
            } else {
                0.0
            };
            s3.broadcast_phone(&json!({"type": "vitals", "vitals": {"cpu": cpu, "ram": ram}}));
        }
    });

    // 4. Bedtime Power Timer tick loop
    let s4 = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let action_to_run: Option<String> = {
                let mut d = s4.data.lock().unwrap();
                if d.timer_end <= 0.0 {
                    None
                } else if d.timer_end <= now_unix() {
                    let mode = d.timer_mode.clone();
                    d.timer_end = 0.0;
                    d.timer_mode.clear();
                    let st = AppState::timer_status_locked(&d);
                    s4.broadcast_all(&json!({"type": "timer_updated", "timer": st}));
                    Some(mode)
                } else {
                    let st = AppState::timer_status_locked(&d);
                    s4.broadcast_all(&json!({"type": "timer_updated", "timer": st}));
                    None
                }
            };
            if let Some(mode) = action_to_run {
                let _ = tokio::task::spawn_blocking(move || win_controls::execute_power_action(&mode)).await;
            }
        }
    });
}

pub async fn start_servers(state: Shared) -> Result<(), String> {
    {
        let d = state.data.lock().unwrap();
        if d.server_running {
            return Ok(());
        }
    }

    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let lan_ips: Vec<String> = win_controls::get_safe_lan_interfaces()
        .into_iter()
        .map(|i| i.ip)
        .collect();

    let cert_paths = tls_cert::ensure_local_certs(&state.config_dir, &lan_ips).ok();
    let cancel = CancellationToken::new();

    {
        let mut d = state.data.lock().unwrap();
        d.server_running = true;
        d.server_cancel = Some(cancel.clone());
        if let Some(ref cp) = cert_paths {
            d.ca_cert_path = Some(cp.ca_cert.clone());
            d.https_ready = true;
        } else {
            d.https_ready = false;
        }
    }

    // 1. HTTP Server (8765)
    let http_router = build_router(state.clone());
    let http_handle = Handle::new();
    let http_handle_stop = http_handle.clone();
    let cancel_http = cancel.clone();
    tokio::spawn(async move {
        cancel_http.cancelled().await;
        http_handle_stop.shutdown();
    });
    tokio::spawn(async move {
        let addr = SocketAddr::from(([0, 0, 0, 0], HTTP_PORT));
        let _ = axum_server::bind(addr)
            .handle(http_handle)
            .serve(http_router.into_make_service_with_connect_info::<SocketAddr>())
            .await;
    });

    // 2. HTTPS Server (8764)
    if let Some(cp) = cert_paths {
        if let Ok(tls_cfg) = RustlsConfig::from_pem_file(&cp.server_cert, &cp.server_key).await {
            let https_router = build_router(state.clone());
            let https_handle = Handle::new();
            let https_handle_stop = https_handle.clone();
            let cancel_https = cancel.clone();
            tokio::spawn(async move {
                cancel_https.cancelled().await;
                https_handle_stop.shutdown();
            });
            tokio::spawn(async move {
                let addr = SocketAddr::from(([0, 0, 0, 0], HTTPS_PORT));
                let _ = axum_server::bind_rustls(addr, tls_cfg)
                    .handle(https_handle)
                    .serve(https_router.into_make_service_with_connect_info::<SocketAddr>())
                    .await;
            });
        }
    }

    state.broadcast_desktop(&json!({"type": "state", "data": state.summary_json()}));
    state.notify_shell_sync();
    Ok(())
}

pub fn stop_servers(state: &Shared) {
    {
        let mut d = state.data.lock().unwrap();
        if let Some(cancel) = d.server_cancel.take() {
            cancel.cancel();
        }
        d.server_running = false;
        d.phone_conns.clear();
        d.cam_live = false;
        d.cam_owner_ip.clear();
        d.cam_owner_name.clear();
    }
    state.notify_shell_sync();
}

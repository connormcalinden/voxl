//! A private upload folder, created afresh for each run. No host paths or symlinks.
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Component, Path, PathBuf};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Params {
    path: Option<String>,
    name: String,
    sub: String,
}

type Reply<T> = Result<T, StatusCode>;

fn relative(name: &str) -> Reply<&Path> {
    let path = Path::new(name);
    if name.contains(['\\', '\0']) || !path.components().all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(path)
}

async fn list(State(root): State<PathBuf>, Query(q): Query<Params>) -> Reply<Json<Value>> {
    let path = relative(q.path.as_deref().unwrap_or(""))?;
    let mut entries = Vec::new();
    for entry in fs::read_dir(root.join(path))
        .map_err(|_| StatusCode::NOT_FOUND)?
        .take(5000)
    {
        let entry = entry.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let meta = entry.metadata().map_err(|_| StatusCode::NOT_FOUND)?;
        let time = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        entries.push(
            json!({"name": entry.file_name().to_string_lossy(), "size":meta.len(),
            "dir":meta.is_dir(),"mtime":time.map_or(0, |t| t.as_millis())}),
        );
    }
    Ok(Json(json!({"path":path,"entries":entries})))
}

fn archive(path: &Path) -> super::Result<Vec<u8>> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default();
    let mut pending = vec![path.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let file = entry.path();
            let name = file.strip_prefix(path)?.to_string_lossy();
            if entry.file_type()?.is_dir() {
                writer.add_directory(name, options)?;
                pending.push(file);
            } else if entry.file_type()?.is_file() {
                writer.start_file(name, options)?;
                writer.write_all(&fs::read(file)?)?;
            }
        }
    }
    Ok(writer.finish()?.into_inner())
}

async fn download(State(root): State<PathBuf>, Query(q): Query<Params>) -> Reply<Response> {
    let file = root.join(relative(q.path.as_deref().unwrap_or(""))?);
    if file.is_dir() {
        let zip = archive(&file).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        return Ok(([(header::CONTENT_TYPE, "application/zip")], zip).into_response());
    }
    Ok(fs::read(file)
        .map_err(|_| StatusCode::NOT_FOUND)?
        .into_response())
}

async fn upload(
    State(root): State<PathBuf>,
    Query(q): Query<Params>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply<Json<Value>> {
    if !headers.contains_key("x-voxl-upload") {
        return Err(StatusCode::FORBIDDEN);
    }
    let name = relative(&q.name)?;
    if q.name.is_empty() || q.name.contains('/') {
        return Err(StatusCode::BAD_REQUEST);
    }
    let folder = root.join(relative(q.path.as_deref().unwrap_or("Uploads"))?);
    if !folder.is_dir() {
        return Err(StatusCode::NOT_FOUND);
    }
    let folder = folder.join(relative(&q.sub)?);
    fs::create_dir_all(&folder).map_err(|_| StatusCode::CONFLICT)?;
    let mut dest = folder.join(name);
    let (stem, ext) = match q.name.rfind('.') {
        Some(i) if i > 0 => q.name.split_at(i),
        _ => (q.name.as_str(), ""),
    };
    for n in 1.. {
        if !dest.exists() {
            break;
        }
        dest = folder.join(format!("{stem} ({n}){ext}"));
    }
    fs::write(&dest, &body).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let path = dest
        .strip_prefix(root)
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok(Json(json!({"path":path,"size":body.len()})))
}

pub fn routes(root: &Path) -> std::io::Result<Router<std::sync::Arc<super::Server>>> {
    let uploads = root.join("Uploads");
    fs::create_dir(&uploads)?;
    fs::write(uploads.join("Example.txt"), "voxl\n")?;
    Ok(Router::new()
        .route("/files/list", get(list))
        .route("/files/download", get(download))
        .route("/files/upload", put(upload))
        .layer(DefaultBodyLimit::max(64 << 20))
        .with_state(root.to_owned()))
}

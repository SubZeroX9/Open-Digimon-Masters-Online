//! A deliberately tiny HTTP/1.1 server: one request per connection, a
//! handful of routes, nothing that needs a web framework.

use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::Shared;

const INDEX_HTML: &str = include_str!("index.html");
const MAX_REQUEST_HEAD: usize = 16 * 1024;
const MUSIC_EXTENSIONS: [&str; 2] = ["mp3", "wav"];

pub async fn serve(listener: TcpListener, shared: Arc<Shared>) -> anyhow::Result<()> {
    loop {
        let (stream, _) = listener.accept().await.context("accepting a browser")?;
        let shared = shared.clone();
        tokio::spawn(async move {
            let _ = handle(stream, &shared).await;
        });
    }
}

struct Request {
    method: String,
    path: String,
    query: String,
    range: Option<String>,
}

struct Response {
    status: &'static str,
    content_type: &'static str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn new(status: &'static str, content_type: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            content_type,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    fn json(value: &serde_json::Value) -> Self {
        Self::new("200 OK", "application/json", value.to_string())
    }

    fn not_found() -> Self {
        Self::new("404 Not Found", "text/plain", "not found")
    }
}

async fn handle(mut stream: TcpStream, shared: &Shared) -> anyhow::Result<()> {
    let Some(request) = read_request(&mut stream).await? else {
        return Ok(());
    };
    let response = route(&request, shared).await;

    let mut head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        response.status,
        response.content_type,
        response.body.len()
    );
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if request.method != "HEAD" {
        stream.write_all(&response.body).await?;
    }
    stream.shutdown().await?;
    Ok(())
}

async fn read_request(stream: &mut TcpStream) -> anyhow::Result<Option<Request>> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 2048];
    let head_end = loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
        if buffer.len() > MAX_REQUEST_HEAD {
            return Ok(None);
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]);
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or_default().split_whitespace();
    let method = first.next().unwrap_or_default().to_string();
    let target = first.next().unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let range = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("range")
            .then(|| value.trim().to_string())
    });
    Ok(Some(Request {
        method,
        path: percent_decode(path),
        query: query.to_string(),
        range,
    }))
}

async fn route(request: &Request, shared: &Shared) -> Response {
    match (request.method.as_str(), request.path.as_str()) {
        ("GET" | "HEAD", "/") => Response::new("200 OK", "text/html; charset=utf-8", INDEX_HTML),
        ("GET", "/state") => Response::json(&shared.world().snapshot()),
        ("POST", "/move") => {
            let x = query_value(&request.query, "x").and_then(|v| v.parse::<i32>().ok());
            let y = query_value(&request.query, "y").and_then(|v| v.parse::<i32>().ok());
            match (x, y) {
                (Some(x), Some(y)) => {
                    let mut world = shared.world();
                    let (width, height) = world.bounds.unwrap_or((i32::MAX, i32::MAX));
                    world.target = Some((x.clamp(0, width), y.clamp(0, height)));
                    Response::json(&json!({"ok": true}))
                }
                _ => Response::new("400 Bad Request", "text/plain", "x and y are required"),
            }
        }
        ("POST", "/stop") => {
            shared.world().target = None;
            Response::json(&json!({"ok": true}))
        }
        ("GET", "/music") => Response::json(&json!(music_files(shared.music_dir.as_deref()))),
        ("GET" | "HEAD", path) if path.starts_with("/music/") => {
            serve_music(
                shared.music_dir.as_deref(),
                &path["/music/".len()..],
                request,
            )
            .await
        }
        _ => Response::not_found(),
    }
}

/// Music files directly inside the folder, sorted by name.
fn music_files(dir: Option<&Path>) -> Vec<String> {
    let Some(entries) = dir.and_then(|dir| std::fs::read_dir(dir).ok()) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| {
            Path::new(name)
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    MUSIC_EXTENSIONS
                        .iter()
                        .any(|known| ext.eq_ignore_ascii_case(known))
                })
        })
        .collect();
    names.sort_by_key(|name| name.to_lowercase());
    names
}

async fn serve_music(dir: Option<&Path>, name: &str, request: &Request) -> Response {
    // Only names from the folder listing are served, so a request can never
    // reach outside the music folder.
    let Some(dir) = dir else {
        return Response::not_found();
    };
    if !music_files(Some(dir)).iter().any(|known| known == name) {
        return Response::not_found();
    }
    let Ok(bytes) = tokio::fs::read(dir.join(name)).await else {
        return Response::not_found();
    };
    let content_type = if name.to_lowercase().ends_with(".wav") {
        "audio/wav"
    } else {
        "audio/mpeg"
    };
    let total = bytes.len();

    if let Some((start, end)) = request
        .range
        .as_deref()
        .and_then(|range| parse_range(range, total))
    {
        let mut response = Response::new("206 Partial Content", content_type, &bytes[start..=end]);
        response.headers.push((
            "Content-Range".into(),
            format!("bytes {start}-{end}/{total}"),
        ));
        response
            .headers
            .push(("Accept-Ranges".into(), "bytes".into()));
        return response;
    }
    let mut response = Response::new("200 OK", content_type, bytes);
    response
        .headers
        .push(("Accept-Ranges".into(), "bytes".into()));
    response
}

/// `bytes=START-` or `bytes=START-END`, clamped to the file.
fn parse_range(header: &str, total: usize) -> Option<(usize, usize)> {
    let spec = header.strip_prefix("bytes=")?;
    let (start, end) = spec.split_once('-')?;
    let start: usize = start.trim().parse().ok()?;
    let end = match end.trim() {
        "" => total.checked_sub(1)?,
        value => value.parse::<usize>().ok()?.min(total.checked_sub(1)?),
    };
    (start <= end).then_some((start, end))
}

fn query_value<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find_map(|(name, value)| (name == key).then_some(value))
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = text.get(index + 1..index + 3)
            && let Ok(value) = u8::from_str_radix(hex, 16)
        {
            out.push(value);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

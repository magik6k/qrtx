//! Sending and receiving files and snippets over an open tunnel stream, with
//! the contents coming from and going to JS.
use std::{collections::HashSet, time::Duration};

use anyhow::{Context, Result, anyhow, bail, ensure};
use iroh::endpoint::{RecvStream, SendStream};
use js_sys::{Array, Function, Reflect, Uint8Array};
use n0_future::time::timeout;
use qrtx_proto::{
    files::{Entry, MAX_MANIFEST, Manifest, Reply},
    read_msg, read_msg_max, write_msg, write_msg_max,
};
use serde::Serialize;
use tracing::info;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use crate::{emit, to_js};

const READ_CHUNK: usize = 64 * 1024;
const SEND_CHUNK: u64 = 1 << 20;

/// `{t: "manifest"}`: what's about to be transferred, once both sides agreed.
#[derive(Serialize)]
struct ManifestEvent {
    t: &'static str,
    summary: String,
    total: u64,
}

impl ManifestEvent {
    fn emit(cb: &Function, m: &Manifest) {
        let ev = Self {
            t: "manifest",
            summary: m.summary(),
            total: m.total_bytes(),
        };
        emit(cb, &to_js(&ev));
    }
}

/// `{t: "file"}`: the chunks that follow belong to this file or snippet.
#[derive(Serialize)]
struct FileEvent<'a> {
    t: &'static str,
    path: &'a str,
    size: u64,
    text: bool,
}

/// `{t: "progress"}`
#[derive(Serialize)]
struct ProgressEvent {
    t: &'static str,
    bytes: u64,
    total: u64,
}

impl ProgressEvent {
    fn emit(cb: &Function, bytes: u64, total: u64) {
        let ev = Self {
            t: "progress",
            bytes,
            total,
        };
        emit(cb, &to_js(&ev));
    }
}

/// Receive whatever the other side sends. `cb` gets the events above, and each
/// chunk of the current file as a bare `Uint8Array`.
pub async fn receive(send: &mut SendStream, recv: &mut RecvStream, cb: &Function) -> Result<u64> {
    let m: Manifest = read_msg_max(recv, MAX_MANIFEST)
        .await?
        .context("the sender hung up")?;
    if let Err(err) = m.validate() {
        let message = format!("{err:#}");
        write_msg(send, &Reply::Reject { message }).await.ok();
        return Err(err);
    }
    let total = m.total_bytes();
    info!("receiving {}", m.summary());
    ManifestEvent::emit(cb, &m);
    write_msg(send, &Reply::Accept).await?;
    let mut buf = vec![0u8; READ_CHUNK];
    let (mut done, mut reported) = (0u64, 0u64);
    for e in m.entries.iter().filter(|e| !e.dir) {
        let ev = FileEvent {
            t: "file",
            path: &e.path,
            size: e.size,
            text: e.text,
        };
        emit(cb, &to_js(&ev));
        let mut left = e.size;
        while left > 0 {
            let want = left.min(READ_CHUNK as u64) as usize;
            let n = recv
                .read(&mut buf[..want])
                .await?
                .context("the transfer ended early")?;
            emit(cb, &Uint8Array::from(&buf[..n]).into());
            left -= n as u64;
            done += n as u64;
            if done - reported >= 256 * 1024 || done == total {
                reported = done;
                ProgressEvent::emit(cb, done, total);
            }
        }
    }
    let mut extra = [0u8; 1];
    ensure!(
        recv.read(&mut extra).await?.is_none(),
        "the sender sent more than it announced"
    );
    write_msg(send, &Reply::Done { bytes: total }).await?;
    send.finish().ok();
    // make sure the sender actually gets our confirmation
    timeout(Duration::from_secs(5), send.stopped()).await.ok();
    info!("received {total} bytes");
    Ok(total)
}

enum Source {
    File(web_sys::File),
    Text(Vec<u8>),
}

/// What the page wants to send.
pub struct Outgoing {
    pub manifest: Manifest,
    /// Same order as the manifest; the page never sends bare directories.
    sources: Vec<Source>,
}

impl Outgoing {
    /// From `[{text: string} | {path: string, file: File}]`.
    pub fn from_js(items: &Array) -> Result<Self> {
        let mut seen = HashSet::new();
        let mut entries = Vec::new();
        let mut sources = Vec::new();
        for item in items.iter() {
            let get = |key: &str| Reflect::get(&item, &key.into()).unwrap_or(JsValue::UNDEFINED);
            let (mut entry, source) = if let Some(text) = get("text").as_string() {
                (Entry::text(text.len() as u64), Source::Text(text.into()))
            } else {
                let file = get("file")
                    .dyn_into::<web_sys::File>()
                    .map_err(|_| anyhow!("not a file"))?;
                let path = get("path").as_string().unwrap_or_else(|| file.name());
                let entry = Entry::file(safe_path(&path), file.size() as u64);
                (entry, Source::File(file))
            };
            entry.path = unique(entry.path, &mut seen);
            entries.push(entry);
            sources.push(source);
        }
        let manifest = Manifest { entries };
        manifest.validate()?;
        Ok(Self { manifest, sources })
    }
}

/// Send `out`; `cb` gets manifest and progress events.
pub async fn send(
    send: &mut SendStream,
    recv: &mut RecvStream,
    out: &Outgoing,
    cb: &Function,
) -> Result<u64> {
    let m = &out.manifest;
    write_msg_max(send, m, MAX_MANIFEST).await?;
    match read_msg::<Reply>(recv).await? {
        Some(Reply::Accept) => {}
        Some(Reply::Reject { message }) => bail!("the receiver refused: {message}"),
        Some(other) => bail!("unexpected reply {other:?}"),
        None => bail!("the receiver hung up"),
    }
    let total = m.total_bytes();
    info!("sending {}", m.summary());
    ManifestEvent::emit(cb, m);
    let mut done = 0u64;
    for (entry, source) in m.entries.iter().zip(&out.sources) {
        match source {
            Source::Text(text) => {
                send.write_all(text).await?;
                done += entry.size;
                ProgressEvent::emit(cb, done, total);
            }
            Source::File(file) => {
                let mut offset = 0u64;
                while offset < entry.size {
                    let end = (offset + SEND_CHUNK).min(entry.size);
                    let data = read_slice(file, offset, end)
                        .await
                        .map_err(|e| anyhow!("can't read {}: {e:?}", entry.path))?;
                    ensure!(
                        data.len() as u64 == end - offset,
                        "{} changed while sending",
                        entry.path
                    );
                    send.write_all(&data).await?;
                    offset = end;
                    done += data.len() as u64;
                    ProgressEvent::emit(cb, done, total);
                }
            }
        }
    }
    send.finish()?;
    match read_msg::<Reply>(recv).await? {
        Some(Reply::Done { bytes }) if bytes == total => {}
        Some(Reply::Reject { message }) => bail!("the receiver failed: {message}"),
        other => bail!("the receiver didn't confirm the transfer ({other:?})"),
    }
    info!("sent {total} bytes");
    Ok(total)
}

async fn read_slice(file: &web_sys::File, start: u64, end: u64) -> Result<Vec<u8>, JsValue> {
    let blob = file.slice_with_f64_and_f64(start as f64, end as f64)?;
    let data = JsFuture::from(blob.array_buffer()).await?;
    Ok(Uint8Array::new(&data).to_vec())
}

/// Paths come from file pickers and dropped folders; make them fit the rules
/// receivers enforce.
fn safe_path(path: &str) -> String {
    let parts: Vec<String> = path
        .split('/')
        .filter(|p| !matches!(*p, "" | "." | ".."))
        .map(|p| p.replace(['\\', '\0'], "_"))
        .collect();
    match parts.is_empty() {
        true => "file".into(),
        false => parts.join("/"),
    }
}

/// `a.jpg` → `a (2).jpg` if that name is taken.
fn unique(path: String, seen: &mut HashSet<String>) -> String {
    let mut candidate = path.clone();
    for i in 2.. {
        if seen.insert(candidate.clone()) {
            break;
        }
        let name_at = path.rfind('/').map_or(0, |i| i + 1);
        candidate = match path[name_at..].rfind('.') {
            Some(dot) if dot > 0 => {
                let (stem, ext) = path.split_at(name_at + dot);
                format!("{stem} ({i}){ext}")
            }
            _ => format!("{path} ({i})"),
        };
    }
    candidate
}

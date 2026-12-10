//! `qrtx send PATH...` and `qrtx recv [DEST]` over the [`qrtx_proto::files`] format.
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use iroh::endpoint::{RecvStream, SendStream};
use qrtx_proto::{
    files::{Entry, MAX_MANIFEST, Manifest, Reply},
    read_msg, read_msg_max, write_msg, write_msg_max,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use crate::{Counted, Progress, part_path, status};

/// Where an entry's contents come from.
#[derive(Debug)]
pub enum Source {
    File(PathBuf),
    Text(Vec<u8>),
}

impl Source {
    pub async fn open(&self) -> Result<Box<dyn AsyncRead + Send + Unpin>> {
        Ok(match self {
            Source::File(path) => Box::new(
                tokio::fs::File::open(path)
                    .await
                    .with_context(|| format!("can't read {}", path.display()))?,
            ),
            Source::Text(text) => Box::new(std::io::Cursor::new(text.clone())),
        })
    }
}

/// What `qrtx send` will send: the manifest plus where each file comes from.
#[derive(Debug)]
pub struct Outgoing {
    pub manifest: Manifest,
    /// Same order as the manifest; `None` for directories.
    sources: Vec<Option<Source>>,
    /// Symlinks and special files found inside directories (not sent).
    pub skipped: usize,
}

impl Outgoing {
    pub fn scan(text: Option<Vec<u8>>, paths: &[PathBuf]) -> Result<Self> {
        let mut out = Outgoing {
            manifest: Manifest::default(),
            sources: Vec::new(),
            skipped: 0,
        };
        if let Some(text) = text {
            out.push(Entry::text(text.len() as u64), Some(Source::Text(text)));
        }
        for path in paths {
            let meta = std::fs::metadata(path)
                .with_context(|| format!("can't read {}", path.display()))?;
            let name = top_name(path)?;
            if meta.is_file() {
                out.push_file(name, path, &meta);
            } else if meta.is_dir() {
                out.push(Entry::dir(name.clone()), None);
                out.walk(path, &name)?;
            } else {
                bail!("{} is not a file or directory", path.display());
            }
        }
        out.manifest
            .validate()
            .map_err(|e| anyhow::anyhow!("{e} (two of the paths have the same name?)"))?;
        Ok(out)
    }

    pub fn has_dirs(&self) -> bool {
        self.manifest.entries.iter().any(|e| e.dir)
    }

    /// One plain file or snippet: the only shape a raw pipe peer can take.
    pub fn single(&self) -> Option<&Source> {
        match self.sources.as_slice() {
            [Some(source)] => Some(source),
            _ => None,
        }
    }

    fn push(&mut self, entry: Entry, source: Option<Source>) {
        self.manifest.entries.push(entry);
        self.sources.push(source);
    }

    fn push_file(&mut self, rel: String, path: &Path, meta: &std::fs::Metadata) {
        let mut entry = Entry::file(rel, meta.len());
        entry.exec = is_exec(meta);
        self.push(entry, Some(Source::File(path.to_owned())));
    }

    fn walk(&mut self, dir: &Path, rel: &str) -> Result<()> {
        let mut items: Vec<_> = std::fs::read_dir(dir)
            .with_context(|| format!("can't read {}", dir.display()))?
            .collect::<std::io::Result<_>>()
            .with_context(|| format!("can't read {}", dir.display()))?;
        items.sort_by_key(|e| e.file_name());
        for item in items {
            let path = item.path();
            let name = item.file_name().into_string().map_err(|n| {
                anyhow::anyhow!("can't send {}: name is not UTF-8 ({n:?})", path.display())
            })?;
            let child = format!("{rel}/{name}");
            // don't follow symlinks inside directories: no loops, no surprises
            let meta = std::fs::symlink_metadata(&path)
                .with_context(|| format!("can't read {}", path.display()))?;
            if meta.is_dir() {
                self.push(Entry::dir(child.clone()), None);
                self.walk(&path, &child)?;
            } else if meta.is_file() {
                self.push_file(child, &path, &meta);
            } else {
                self.skipped += 1;
            }
        }
        Ok(())
    }
}

/// The name a top-level path is sent under (`./photos/` → `photos`, `.` → the cwd's name).
fn top_name(path: &Path) -> Result<String> {
    let name = match path.components().next_back() {
        Some(Component::Normal(n)) => n.to_owned(),
        _ => std::fs::canonicalize(path)?
            .file_name()
            .with_context(|| {
                format!(
                    "can't send {} as a whole; name the files inside it",
                    path.display()
                )
            })?
            .to_owned(),
    };
    name.into_string()
        .map_err(|n| anyhow::anyhow!("can't send {}: name is not UTF-8 ({n:?})", path.display()))
}

#[cfg(unix)]
fn is_exec(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_exec(_: &std::fs::Metadata) -> bool {
    false
}

/// Ask a yes/no question on the terminal (works under `curl … | sh`, where
/// stdin is the script).
pub fn confirm(question: &str) -> Result<bool> {
    use std::io::{BufRead, Write};
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .context("no terminal to ask for confirmation; pass --yes")?;
    write!(&tty, "qrtx: {question} [y/N] ")?;
    (&tty).flush()?;
    let mut answer = String::new();
    std::io::BufReader::new(&tty).read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// Sender side of the framed transfer.
pub async fn send_files(
    send: &mut SendStream,
    recv: &mut RecvStream,
    out: &Outgoing,
) -> Result<()> {
    let m = &out.manifest;
    write_msg_max(send, m, MAX_MANIFEST).await?;
    match read_msg::<Reply>(recv).await? {
        Some(Reply::Accept) => {}
        Some(Reply::Reject { message }) => bail!("the receiver refused: {message}"),
        Some(other) => bail!("unexpected reply {other:?}"),
        None => bail!("the receiver hung up"),
    }
    let total = m.total_bytes();
    let progress = Progress::start("sending", "sent", m.label(), Some(total));
    for (entry, source) in m.entries.iter().zip(&out.sources) {
        let Some(source) = source else { continue };
        let input = source.open().await?;
        let mut input = Counted::new(input.take(entry.size), progress.counter());
        let n = tokio::io::copy(&mut input, send).await?;
        ensure!(n == entry.size, "{} shrank while sending", entry.path);
    }
    send.finish()?;
    match read_msg::<Reply>(recv).await? {
        Some(Reply::Done { bytes }) if bytes == total => {}
        Some(Reply::Reject { message }) => bail!("the receiver failed: {message}"),
        other => bail!("the receiver didn't confirm the transfer ({other:?})"),
    }
    progress.finish();
    Ok(())
}

/// Where an incoming entry goes.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    Path(PathBuf),
    /// Snippets are printed, unless we were told where to save things.
    Stdout,
}

/// Where every entry of an incoming manifest will land.
fn plan(m: &Manifest, dest: Option<&Path>, force: bool) -> Result<Vec<Target>> {
    m.validate()?;
    let single_file = matches!(m.entries.as_slice(), [e] if !e.dir);
    let root = dest.unwrap_or(Path::new("."));
    let targets: Vec<Target> = match dest {
        // `qrtx recv out.bin`: a single file can be renamed
        Some(d) if single_file && !d.is_dir() && !d.to_string_lossy().ends_with('/') => {
            vec![Target::Path(d.to_owned())]
        }
        _ => m
            .entries
            .iter()
            .map(|e| match (e.text, dest) {
                (true, None) => Target::Stdout,
                _ => Target::Path(e.path.split('/').fold(root.to_owned(), |p, c| p.join(c))),
            })
            .collect(),
    };
    for (e, t) in m.entries.iter().zip(&targets) {
        let Target::Path(t) = t else { continue };
        match (e.dir, t.symlink_metadata()) {
            (true, Ok(meta)) if !meta.is_dir() => {
                bail!("{} exists and is not a directory", t.display())
            }
            (false, Ok(meta)) if meta.is_dir() => {
                bail!("{} exists and is a directory", t.display())
            }
            (false, Ok(_)) if !force => {
                bail!("{} already exists (use --force to overwrite)", t.display())
            }
            _ => {}
        }
    }
    Ok(targets)
}

/// Print a received snippet: byte for byte into a pipe or file, but without
/// anything that could drive the terminal if that's where it ends up.
fn print_snippet(text: &[u8]) -> Result<()> {
    use std::io::{IsTerminal, Write};
    let mut out = std::io::stdout().lock();
    if out.is_terminal() {
        let text = printable(&String::from_utf8_lossy(text));
        out.write_all(text.as_bytes())?;
        if !text.ends_with('\n') {
            out.write_all(b"\n")?;
        }
    } else {
        out.write_all(text)?;
    }
    Ok(out.flush()?)
}

/// Replaces control characters (escape sequences, cursor movement) except
/// newlines and tabs.
fn printable(text: &str) -> String {
    text.replace("\r\n", "\n")
        .chars()
        .map(|c| match c {
            '\n' | '\t' => c,
            c if c.is_control() => '\u{fffd}',
            c => c,
        })
        .collect()
}

/// Receiver side of the framed transfer.
pub async fn recv_files(
    send: &mut SendStream,
    recv: &mut RecvStream,
    dest: Option<&Path>,
    force: bool,
) -> Result<()> {
    let m: Manifest = read_msg_max(recv, MAX_MANIFEST)
        .await?
        .context("the sender hung up")?;
    let targets = match plan(&m, dest, force) {
        Ok(t) => t,
        Err(err) => {
            write_msg(
                send,
                &Reply::Reject {
                    message: format!("{err:#}"),
                },
            )
            .await
            .ok();
            send.finish().ok();
            return Err(err);
        }
    };
    write_msg(send, &Reply::Accept).await?;
    let total = m.total_bytes();
    // a renamed single file is reported under its new name
    let label = match targets.as_slice() {
        [Target::Path(t)] if !m.entries[0].dir => crate::file_name(t),
        _ => m.label(),
    };
    let mut snippets = Vec::new();
    let progress = Progress::start("receiving", "received", label, Some(total));
    for (entry, target) in m.entries.iter().zip(&targets) {
        let Target::Path(target) = target else {
            // validated to be small
            let mut text = Vec::new();
            let mut input = Counted::new((&mut *recv).take(entry.size), progress.counter());
            input.read_to_end(&mut text).await?;
            ensure!(
                text.len() as u64 == entry.size,
                "the transfer ended early (in the text)"
            );
            snippets.push(text);
            continue;
        };
        if entry.dir {
            tokio::fs::create_dir_all(target)
                .await
                .with_context(|| format!("can't create {}", target.display()))?;
            continue;
        }
        if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("can't create {}", parent.display()))?;
        }
        let part = part_path(target);
        let res = async {
            let mut file = tokio::fs::File::create(&part)
                .await
                .with_context(|| format!("can't write {}", part.display()))?;
            let mut output = Counted::new(&mut file, progress.counter());
            let n = tokio::io::copy(&mut (&mut *recv).take(entry.size), &mut output).await?;
            ensure!(
                n == entry.size,
                "the transfer ended early (in {})",
                entry.path
            );
            file.flush().await?;
            set_exec(&file, entry.exec).await;
            tokio::fs::rename(&part, target)
                .await
                .with_context(|| format!("can't save {}", target.display()))
        }
        .await;
        if let Err(err) = res {
            tokio::fs::remove_file(&part).await.ok();
            return Err(err);
        }
    }
    let mut extra = [0u8; 1];
    ensure!(
        recv.read(&mut extra).await?.is_none(),
        "the sender sent more than it announced"
    );
    write_msg(send, &Reply::Done { bytes: total }).await?;
    send.finish()?;
    // make sure the sender actually gets our confirmation
    send.stopped().await.ok();
    progress.finish();
    for text in &snippets {
        print_snippet(text)?;
    }
    if m.entries.len() > snippets.len() && m.entries.len() > 1 {
        status(format_args!(
            "saved under {}",
            dest.unwrap_or(Path::new(".")).display()
        ));
    }
    Ok(())
}

#[cfg(unix)]
async fn set_exec(file: &tokio::fs::File, exec: bool) {
    use std::os::unix::fs::PermissionsExt;
    if !exec {
        return;
    }
    if let Ok(meta) = file.metadata().await {
        let mut perms = meta.permissions();
        perms.set_mode(perms.mode() | ((perms.mode() & 0o444) >> 2));
        file.set_permissions(perms).await.ok();
    }
}

#[cfg(not(unix))]
async fn set_exec(_: &tokio::fs::File, _: bool) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippets_cannot_drive_the_terminal() {
        assert_eq!(
            printable("fn main() {\n\tok()\n}\r\n"),
            "fn main() {\n\tok()\n}\n"
        );
        assert_eq!(printable("żółć 🦀"), "żółć 🦀");
        // clear screen, set title, C1 control sequence, overwrite the line
        for evil in [
            "\x1b[2J",
            "\x1b]0;pwned\x07",
            "\u{9b}2J",
            "safe\rrm -rf",
            "\x08",
        ] {
            let out = printable(evil);
            assert!(!out.chars().any(char::is_control), "{evil:?} -> {out:?}");
        }
    }

    #[test]
    fn snippets_are_printed_unless_told_where_to_save() {
        let m = Manifest {
            entries: vec![Entry::text(5), Entry::file("a.bin", 1)],
        };
        assert_eq!(
            plan(&m, None, false).unwrap(),
            [Target::Stdout, Target::Path("./a.bin".into())]
        );
        assert_eq!(
            plan(&m, Some(Path::new("no-such-dir/")), false).unwrap(),
            [
                Target::Path("no-such-dir/snippet.txt".into()),
                Target::Path("no-such-dir/a.bin".into())
            ]
        );
        let only_text = Manifest {
            entries: vec![Entry::text(5)],
        };
        assert_eq!(
            plan(&only_text, Some(Path::new("no-such-file")), false).unwrap(),
            [Target::Path("no-such-file".into())]
        );
    }
}

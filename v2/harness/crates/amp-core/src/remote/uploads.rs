//! Remote attachments, the harness side (protocol.md 5.9.5, #6274): the files a paired device
//! uploads in `attach` chunks, kept in the harness's **state** directory (never the repo or the
//! working directory, so an upload can't land in a commit) until a prompt names them.
//!
//! Layout: `<state>/uploads/<chat session id>/<upload_id>-<safe name>`, the directories 0700, the
//! files 0600, each written as `<…>.part` and renamed when its size and SHA-256 match.
//!
//! [`Uploads`] is one remote session's view of them. It checks the limits at `start` (10 MiB a
//! file, one upload in progress per device, 8 ready-but-unsent uploads, 100 MiB on disk), takes
//! chunks strictly in order, completes an upload when the bytes reach its size, and lets a prompt
//! **claim** ready uploads all at once ([`Uploads::claim`]). It drops an upload with no chunk for
//! 120 s, deletes a ready upload no prompt named within an hour, and deletes everything unsent
//! when the remote session ends ([`Uploads::end`]). A claimed file stays: the model was told its
//! path. [`sweep_old`] deletes chat sessions' uploads 7 days after they were last written, and
//! `.part` files a killed harness left behind.
//!
//! Every name that reaches the disk is built here: the device's `name` only through
//! [`safe_name`], the `upload_id` and the chat session id only when they match `[A-Za-z0-9_-]`,
//! so no path a device sends can leave the session's directory.

use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

use super::envelope::{self, AttachmentInfo, Code};

/// An upload with no chunk for this long is dropped (5.9.5).
pub const UPLOAD_IDLE_MS: i64 = 120_000;
/// A ready upload that no prompt names within this long is deleted.
pub const READY_TTL_MS: i64 = 3_600_000;
/// At most this many ready-but-unsent uploads per remote session.
pub const READY_MAX: usize = 8;
/// At most this many bytes of upload files on disk per remote session.
pub const DISK_MAX: u64 = 100 * 1024 * 1024;
/// A chat session's uploads are deleted this long after the directory was last written.
pub const KEEP_MS: i64 = 7 * 24 * 3600 * 1000;
/// The safe name is cut to this many bytes.
pub const SAFE_NAME_MAX: usize = 100;
/// The uploads root's name in the state dir: `<state>/uploads`.
pub const UPLOADS_DIR: &str = "uploads";

/// The directory the remote link fills for the chat that writes `session_file`:
/// `<state>/uploads/<session_dir_name(file stem)>`. The tool policy lets that chat read it
/// (#6317). `None` when the file has no stem.
pub fn session_uploads_dir(state: &Path, session_file: &Path) -> Option<PathBuf> {
    let stem = session_file.file_stem()?.to_string_lossy();
    Some(state.join(UPLOADS_DIR).join(session_dir_name(&stem)))
}

/// The name on disk for a device's `name`: its last path component, every character outside
/// `[A-Za-z0-9._-]` replaced by `_`, no leading `.`, cut to 100 bytes; `file` when nothing is
/// left. `../../etc/passwd` is `passwd`; `..` is `file`.
pub fn safe_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let mapped: String = last
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = mapped.trim_start_matches('.');
    // Only ASCII is left, so a byte cut is a char cut.
    let cut = &trimmed[..trimmed.len().min(SAFE_NAME_MAX)];
    if cut.is_empty() {
        "file".to_owned()
    } else {
        cut.to_owned()
    }
}

/// `[A-Za-z0-9_-]{1,64}`: the form of an `upload_id` (checked by the envelope too) and of a
/// directory name built from an id.
pub fn is_plain_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The chat session's directory name: `id` when it is a plain id, else `id` with every other
/// character replaced by `_` and cut to 64 bytes (`session` when nothing usable is left).
pub fn session_dir_name(id: &str) -> String {
    let mapped: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if mapped.trim_matches('_').is_empty() {
        "session".to_owned()
    } else {
        mapped
    }
}

/// The image type of `head` (a file's first bytes) when it is PNG, JPEG, GIF or WebP, whatever
/// the browser's `mime` said (5.9.5); anything else (an SVG too) is a file.
pub fn sniff_image(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// A ready upload a prompt claimed: what the model is told, and where the file is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptAttachment {
    /// `user_message.attachments`' item (`image` from the sniffed content).
    pub info: AttachmentInfo,
    /// The file, absolute.
    pub path: PathBuf,
    /// The sniffed image type when [`AttachmentInfo::image`].
    pub image_mime: Option<&'static str>,
}

impl PromptAttachment {
    /// The line the model gets for it (5.9.5):
    /// `[attached: <name> (<mime>, <size> bytes) at <absolute path>]`. The name is display text:
    /// control characters and brackets are replaced so it can't end the line early.
    pub fn model_line(&self) -> String {
        let name: String = self
            .info
            .name
            .chars()
            .map(|c| {
                if c.is_control() || matches!(c, '[' | ']') {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        let mime = self.image_mime.unwrap_or(&self.info.mime);
        format!(
            "[attached: {name} ({mime}, {} bytes) at {}]",
            self.info.size,
            self.path.display()
        )
    }
}

/// A prompt's text for the model with one `[attached: …]` line per attachment after it (5.9.5).
/// The `[remote: …]` tag is the host's to add in front, as for any remote prompt.
pub fn prompt_with_attachments(text: &str, attachments: &[PromptAttachment]) -> String {
    let lines: Vec<String> = attachments
        .iter()
        .map(PromptAttachment::model_line)
        .collect();
    if text.trim().is_empty() {
        lines.join("\n")
    } else {
        format!("{text}\n\n{}", lines.join("\n"))
    }
}

/// What a chunk did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkOutcome {
    /// More to come: no ack.
    More,
    /// The last chunk: size and hash match, the upload is ready (`ack done`).
    Ready,
}

#[derive(Debug)]
enum Phase {
    /// Receiving: the `.part` file is open.
    Receiving {
        file: File,
        hasher: Sha256,
        received: u64,
        next_index: u32,
        head: Vec<u8>,
        last_ms: i64,
    },
    /// Complete and renamed, waiting for a prompt.
    Ready {
        at_ms: i64,
        image_mime: Option<&'static str>,
    },
}

#[derive(Debug)]
struct Upload {
    name: String,
    mime: String,
    size: u64,
    sha256: [u8; 32],
    part: PathBuf,
    path: PathBuf,
    phase: Phase,
}

/// One remote session's uploads (5.9.5). Keyed by (device, upload_id): one device's id never
/// reaches another device's upload.
#[derive(Debug)]
pub struct Uploads {
    /// `<state>/uploads`.
    root: PathBuf,
    /// The chat session's directory in it, where new uploads land. It follows the chat's session
    /// file ([`Self::set_chat`], #6332): each upload keeps the paths it was started with.
    dir: PathBuf,
    live: HashMap<(String, String), Upload>,
    /// Every (device, upload_id) this remote session has seen: an id is used once.
    used: std::collections::HashSet<(String, String)>,
    /// Bytes this remote session put (or is putting) on disk, claimed files included.
    disk: u64,
}

impl Uploads {
    /// The uploads of one chat session under `root` (`<state>/uploads`). Nothing is created
    /// until the first `start`. Also deletes what [`sweep_old`] finds under `root`.
    pub fn new(root: &Path, chat_session_id: &str) -> Self {
        sweep_old(root);
        Self {
            root: root.to_path_buf(),
            dir: root.join(session_dir_name(chat_session_id)),
            live: HashMap::new(),
            used: Default::default(),
            disk: 0,
        }
    }

    /// The chat session's upload directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The uploads root, `<state>/uploads`.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The chat now writes another session (a `/sessions` resume, #6332): new uploads land in
    /// its directory. Uploads already started keep theirs until [`Self::relocate`] moves them.
    pub fn set_chat(&mut self, chat_session_id: &str) {
        self.dir = self.root.join(session_dir_name(chat_session_id));
    }

    /// Moves every claimed file that isn't in the chat's directory now (it was uploaded before a
    /// `/sessions` resume) into it, so the path the model is told is one its file tools may read
    /// (the policy's own uploads directory, #6332). An existing file is never replaced: the moved
    /// one gets a `<n>-` prefix. A file that can't be moved keeps its path.
    pub fn relocate(&mut self, attachments: &mut [PromptAttachment]) {
        let dir = absolute(&self.dir);
        for a in attachments.iter_mut() {
            if a.path.parent() == Some(dir.as_path()) {
                continue;
            }
            let Some(name) = a.path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
                continue;
            };
            if let Err(e) = ensure_private_dir(&dir) {
                tracing::warn!(error = %e, "remote: the uploads directory couldn't be created");
                return;
            }
            let target = (1..=100)
                .map(|n| {
                    if n == 1 {
                        dir.join(&name)
                    } else {
                        dir.join(format!("{n}-{name}"))
                    }
                })
                .find(|t| !t.exists());
            let Some(target) = target else { continue };
            match fs::rename(&a.path, &target) {
                Ok(()) => a.path = target,
                Err(e) => tracing::warn!(error = %e, "remote: an upload couldn't be moved"),
            }
        }
    }

    fn ready_count(&self) -> usize {
        self.live
            .values()
            .filter(|u| matches!(u.phase, Phase::Ready { .. }))
            .count()
    }

    /// `attach` `start`: checks the limits and opens the upload (`ack started`).
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &mut self,
        device_id: &str,
        upload_id: &str,
        name: &str,
        mime: &str,
        size: u64,
        sha256: [u8; 32],
        now_ms: i64,
    ) -> Result<(), Code> {
        if !is_plain_id(upload_id) || size == 0 {
            return Err(Code::InvalidBody);
        }
        envelope::attach_size_check(size)?;
        let key = (device_id.to_owned(), upload_id.to_owned());
        // An id is unique per device for the remote session (5.9.5).
        if self.used.contains(&key) {
            return Err(Code::InvalidBody);
        }
        let in_progress = self
            .live
            .iter()
            .any(|((d, _), u)| d == device_id && matches!(u.phase, Phase::Receiving { .. }));
        if in_progress
            || self.ready_count() >= READY_MAX
            || self.disk.saturating_add(size) > DISK_MAX
        {
            return Err(Code::UploadQuota);
        }
        let path = self.dir.join(format!("{upload_id}-{}", safe_name(name)));
        let part = path.with_file_name(format!(
            "{}.part",
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
        let file = create_private(&self.dir, &part).map_err(|e| {
            tracing::warn!(error = %e, "remote: an upload file couldn't be created");
            Code::InternalError
        })?;
        self.used.insert(key.clone());
        self.disk += size;
        self.live.insert(
            key,
            Upload {
                name: name.to_owned(),
                mime: mime.to_owned(),
                size,
                sha256,
                part,
                path,
                phase: Phase::Receiving {
                    file,
                    hasher: Sha256::new(),
                    received: 0,
                    next_index: 0,
                    head: Vec::new(),
                    last_ms: now_ms,
                },
            },
        );
        Ok(())
    }

    /// `attach` `chunk`: appends it when it is exactly the next one, with exactly the expected
    /// length. Any failure ends the upload (its file is deleted, later chunks are
    /// `unknown_upload`).
    pub fn chunk(
        &mut self,
        device_id: &str,
        upload_id: &str,
        index: u32,
        data: &[u8],
        now_ms: i64,
    ) -> Result<ChunkOutcome, Code> {
        let key = (device_id.to_owned(), upload_id.to_owned());
        let Some(up) = self.live.get_mut(&key) else {
            return Err(Code::UnknownUpload);
        };
        let size = up.size;
        let result = match &mut up.phase {
            // A chunk after completion is a repeat.
            Phase::Ready { .. } => Err(Code::BadChunk),
            Phase::Receiving {
                file,
                hasher,
                received,
                next_index,
                head,
                last_ms,
            } => {
                if index != *next_index
                    || envelope::chunk_expected_len(size, index) != Some(data.len())
                {
                    Err(Code::BadChunk)
                } else if let Err(e) = file.write_all(data) {
                    tracing::warn!(error = %e, "remote: an upload chunk couldn't be written");
                    Err(Code::InternalError)
                } else {
                    hasher.update(data);
                    if head.len() < 16 {
                        head.extend(data.iter().take(16 - head.len()));
                    }
                    *received += data.len() as u64;
                    *next_index += 1;
                    *last_ms = now_ms;
                    Ok(*received >= size)
                }
            }
        };
        match result {
            Ok(false) => Ok(ChunkOutcome::More),
            Ok(true) => self.complete(key, now_ms),
            Err(code) => {
                // A refused chunk ends the upload, even a repeat after it was ready.
                self.drop_upload(&key);
                Err(code)
            }
        }
    }

    /// The last chunk arrived: check the hash, then rename `.part` to the final name.
    fn complete(&mut self, key: (String, String), now_ms: i64) -> Result<ChunkOutcome, Code> {
        let Some(up) = self.live.get_mut(&key) else {
            return Err(Code::UnknownUpload);
        };
        let Phase::Receiving {
            file, hasher, head, ..
        } = std::mem::replace(
            &mut up.phase,
            Phase::Ready {
                at_ms: 0,
                image_mime: None,
            },
        )
        else {
            return Err(Code::BadChunk);
        };
        let digest: [u8; 32] = hasher.finalize().into();
        let synced = file.sync_all();
        drop(file);
        if digest != up.sha256 {
            self.drop_upload(&key);
            return Err(Code::UploadMismatch);
        }
        if let Err(e) = synced.and_then(|()| fs::rename(&up.part, &up.path)) {
            tracing::warn!(error = %e, "remote: a finished upload couldn't be renamed");
            self.drop_upload(&key);
            return Err(Code::InternalError);
        }
        if let Some(up) = self.live.get_mut(&key) {
            up.phase = Phase::Ready {
                at_ms: now_ms,
                image_mime: sniff_image(&head),
            };
        }
        Ok(ChunkOutcome::Ready)
    }

    /// `attach` `cancel`: drops an upload in progress or ready and unsent, and deletes its file.
    /// One that is unknown (never started, already dropped, claimed, another device's) has
    /// nothing to drop: still `done`, and a claimed file stays.
    pub fn cancel(&mut self, device_id: &str, upload_id: &str) {
        self.drop_upload(&(device_id.to_owned(), upload_id.to_owned()));
    }

    /// A prompt names `ids`: all of them must be this device's ready uploads, else
    /// `unknown_upload` and nothing is claimed (5.9.5: nothing is half-sent). Claimed uploads
    /// leave this map (they can't be named again) and their files stay.
    pub fn claim(
        &mut self,
        device_id: &str,
        ids: &[String],
    ) -> Result<Vec<PromptAttachment>, Code> {
        let keys: Vec<(String, String)> = ids
            .iter()
            .map(|id| (device_id.to_owned(), id.clone()))
            .collect();
        let all_ready = keys.iter().all(|k| {
            self.live
                .get(k)
                .is_some_and(|u| matches!(u.phase, Phase::Ready { .. }))
        });
        let distinct = keys.iter().collect::<std::collections::HashSet<_>>().len() == keys.len();
        if !all_ready || !distinct {
            return Err(Code::UnknownUpload);
        }
        Ok(keys
            .into_iter()
            .filter_map(|k| {
                let up = self.live.remove(&k)?;
                let Phase::Ready { image_mime, .. } = up.phase else {
                    return None;
                };
                Some(PromptAttachment {
                    info: AttachmentInfo {
                        upload_id: k.1,
                        name: up.name,
                        mime: up.mime,
                        size: up.size,
                        image: image_mime.is_some(),
                    },
                    path: absolute(&up.path),
                    image_mime,
                })
            })
            .collect())
    }

    /// Claimed uploads whose prompt never reached the model (a queued prompt `stop` dropped):
    /// deleted, like unsent ones.
    pub fn discard(&mut self, attachments: &[PromptAttachment]) {
        for a in attachments {
            remove_quietly(&a.path);
            self.disk = self.disk.saturating_sub(a.info.size);
        }
    }

    /// The timeouts: an upload with no chunk for 120 s is dropped, a ready one no prompt named
    /// within an hour is deleted. Returns what went, as (device, upload_id).
    pub fn sweep(&mut self, now_ms: i64) -> Vec<(String, String)> {
        let stale: Vec<(String, String)> = self
            .live
            .iter()
            .filter(|(_, u)| match &u.phase {
                Phase::Receiving { last_ms, .. } => now_ms - last_ms > UPLOAD_IDLE_MS,
                Phase::Ready { at_ms, .. } => now_ms - at_ms > READY_TTL_MS,
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in &stale {
            self.drop_upload(k);
        }
        stale
    }

    /// The remote session ended: every upload in progress or ready and unsent is deleted.
    /// Claimed files stay (the model was told about them).
    pub fn end(&mut self) {
        let keys: Vec<_> = self.live.keys().cloned().collect();
        for k in &keys {
            self.drop_upload(k);
        }
    }

    fn drop_upload(&mut self, key: &(String, String)) {
        if let Some(up) = self.live.remove(key) {
            match up.phase {
                Phase::Receiving { file, .. } => {
                    drop(file);
                    remove_quietly(&up.part);
                }
                Phase::Ready { .. } => remove_quietly(&up.path),
            }
            // The `.part` may also be left from a failed rename.
            remove_quietly(&up.part);
            self.disk = self.disk.saturating_sub(up.size);
        }
    }
}

impl Drop for Uploads {
    fn drop(&mut self) {
        self.end();
    }
}

fn absolute(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_owned()
    } else {
        std::env::current_dir()
            .map(|d| d.join(p))
            .unwrap_or_else(|_| p.to_owned())
    }
}

fn remove_quietly(p: &Path) {
    if let Err(e) = fs::remove_file(p)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!(error = %e, "remote: an upload file couldn't be deleted");
    }
}

/// Makes `dir` (and its parent, `<state>/uploads`) 0700.
fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Some(parent) = dir.parent() {
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Makes `dir` (and its parent, `<state>/uploads`) 0700 and creates `file` 0600, new.
fn create_private(dir: &Path, file: &Path) -> std::io::Result<File> {
    ensure_private_dir(dir)?;
    let mut o = OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(file)
}

/// Under `root` (`<state>/uploads`): deletes `.part` files not written for [`UPLOAD_IDLE_MS`]
/// (a harness killed mid-upload left them; a live upload in another chat's process writes its
/// `.part` at least that often, so it is left alone) and every chat session directory not
/// written for [`KEEP_MS`]. Errors are ignored: it runs again next time.
pub fn sweep_old(root: &Path) {
    let Ok(dirs) = fs::read_dir(root) else {
        return;
    };
    for d in dirs.flatten() {
        let path = d.path();
        // Never follow a link out of the uploads directory.
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        if age_ms(&meta) > KEEP_MS {
            let _ = fs::remove_dir_all(&path);
            continue;
        }
        if let Ok(files) = fs::read_dir(&path) {
            for f in files.flatten() {
                if f.file_name().to_string_lossy().ends_with(".part")
                    && f.metadata().is_ok_and(|m| age_ms(&m) > UPLOAD_IDLE_MS)
                {
                    remove_quietly(&f.path());
                }
            }
        }
    }
}

/// How long ago `meta` was last modified (0 when unknown or in the future).
fn age_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|m| m.elapsed().ok())
        .map(|e| e.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::envelope::ATTACH_CHUNK_BYTES;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "amp-uploads-{}-{}",
            std::process::id(),
            crate::remote::crypto::b64u(&crate::remote::crypto::random_bytes(6))
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn sha(b: &[u8]) -> [u8; 32] {
        Sha256::digest(b).into()
    }

    fn send_all(u: &mut Uploads, dev: &str, id: &str, data: &[u8]) -> Result<ChunkOutcome, Code> {
        let mut last = Ok(ChunkOutcome::More);
        for (i, c) in data.chunks(ATTACH_CHUNK_BYTES).enumerate() {
            last = u.chunk(dev, id, i as u32, c, 0);
            last.clone()?;
        }
        last
    }

    #[test]
    fn safe_names_never_leave_the_directory() {
        assert_eq!(safe_name("photo 1.png"), "photo_1.png");
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name("..\\..\\win.ini"), "win.ini");
        assert_eq!(safe_name(".."), "file");
        assert_eq!(safe_name("a/"), "file");
        assert_eq!(safe_name(".bashrc"), "bashrc");
        assert_eq!(safe_name("résumé.pdf"), "r_sum_.pdf");
        assert_eq!(safe_name(&"x".repeat(300)).len(), SAFE_NAME_MAX);
        assert_eq!(session_dir_name("../x"), "___x");
        assert_eq!(session_dir_name("/"), "session");
        assert!(!is_plain_id("../a"));
    }

    #[test]
    fn sniffs_images_by_content() {
        assert_eq!(sniff_image(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(sniff_image(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(sniff_image(b"GIF89a.."), Some("image/gif"));
        assert_eq!(sniff_image(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_image(b"<svg xmlns="), None);
    }

    #[test]
    fn a_chunked_file_lands_intact_and_is_claimed_once() {
        let root = tmp();
        let mut u = Uploads::new(&root, "chat-1");
        let data: Vec<u8> = (0..100_001u32).map(|i| (i * 7) as u8).collect();
        u.start(
            "d1",
            "u1",
            "../notes.txt",
            "text/plain",
            100_001,
            sha(&data),
            0,
        )
        .unwrap();
        assert_eq!(send_all(&mut u, "d1", "u1", &data), Ok(ChunkOutcome::Ready));
        let path = root.join("chat-1").join("u1-notes.txt");
        assert_eq!(fs::read(&path).unwrap(), data);
        assert!(!path.with_file_name("u1-notes.txt.part").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(&root.join("chat-1")), 0o700);
        }
        // Another device can't name it; a missing id refuses the whole prompt.
        assert_eq!(u.claim("d2", &["u1".into()]), Err(Code::UnknownUpload));
        assert_eq!(
            u.claim("d1", &["u1".into(), "nope".into()]),
            Err(Code::UnknownUpload)
        );
        let got = u.claim("d1", &["u1".into()]).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].info.name, "../notes.txt");
        assert!(!got[0].info.image);
        assert!(got[0].path.is_absolute());
        assert!(
            got[0]
                .model_line()
                .starts_with("[attached: ../notes.txt (text/plain, 100001 bytes) at /")
        );
        // Claimed: can't be named again, and the session end keeps the file.
        assert_eq!(u.claim("d1", &["u1".into()]), Err(Code::UnknownUpload));
        u.end();
        assert!(path.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_and_out_of_order_uploads_are_dropped() {
        let root = tmp();
        let mut u = Uploads::new(&root, "c");
        let data = vec![1u8; 50_000];
        // Wrong hash: upload_mismatch, nothing left on disk.
        u.start(
            "d",
            "a",
            "a.bin",
            "application/octet-stream",
            50_000,
            [0; 32],
            0,
        )
        .unwrap();
        assert_eq!(
            u.chunk("d", "a", 0, &data[..ATTACH_CHUNK_BYTES], 0),
            Ok(ChunkOutcome::More)
        );
        assert_eq!(
            u.chunk("d", "a", 1, &data[ATTACH_CHUNK_BYTES..], 0),
            Err(Code::UploadMismatch)
        );
        assert_eq!(fs::read_dir(root.join("c")).unwrap().count(), 0);
        assert_eq!(u.claim("d", &["a".into()]), Err(Code::UnknownUpload));
        // A gap: bad_chunk, then the upload is gone.
        u.start(
            "d",
            "b",
            "b.bin",
            "application/octet-stream",
            50_000,
            sha(&data),
            0,
        )
        .unwrap();
        assert_eq!(
            u.chunk("d", "b", 1, &data[ATTACH_CHUNK_BYTES..], 0),
            Err(Code::BadChunk)
        );
        assert_eq!(
            u.chunk("d", "b", 0, &data[..ATTACH_CHUNK_BYTES], 0),
            Err(Code::UnknownUpload)
        );
        // A short middle chunk.
        u.start(
            "d",
            "c",
            "c.bin",
            "application/octet-stream",
            50_000,
            sha(&data),
            0,
        )
        .unwrap();
        assert_eq!(u.chunk("d", "c", 0, &data[..100], 0), Err(Code::BadChunk));
        // An id is used once.
        assert_eq!(
            u.start("d", "a", "a.bin", "text/plain", 1, sha(b"x"), 0),
            Err(Code::InvalidBody)
        );
        assert_eq!(fs::read_dir(root.join("c")).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn limits_are_checked_at_start() {
        let root = tmp();
        let mut u = Uploads::new(&root, "c");
        assert_eq!(
            u.start(
                "d",
                "big",
                "x",
                "a/b",
                envelope::ATTACH_MAX_SIZE + 1,
                [0; 32],
                0
            ),
            Err(Code::UploadTooLarge)
        );
        u.start("d", "one", "x", "a/b", 10, [0; 32], 0).unwrap();
        // One in progress per device; another device may start its own.
        assert_eq!(
            u.start("d", "two", "x", "a/b", 10, [0; 32], 0),
            Err(Code::UploadQuota)
        );
        u.start("e", "two", "x", "a/b", 10, [0; 32], 0).unwrap();
        u.cancel("d", "one");
        u.cancel("e", "two");
        // 8 ready-but-unsent per session.
        for i in 0..READY_MAX {
            let id = format!("r{i}");
            u.start("d", &id, "x", "a/b", 1, sha(b"z"), 0).unwrap();
            assert_eq!(u.chunk("d", &id, 0, b"z", 0), Ok(ChunkOutcome::Ready));
        }
        assert_eq!(
            u.start("d", "r9", "x", "a/b", 1, sha(b"z"), 0),
            Err(Code::UploadQuota)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn disk_quota_counts_claimed_files() {
        let root = tmp();
        let mut u = Uploads::new(&root, "c");
        u.disk = DISK_MAX - 5;
        assert_eq!(
            u.start("d", "a", "x", "a/b", 6, [0; 32], 0),
            Err(Code::UploadQuota)
        );
        u.start("d", "a", "x", "a/b", 5, [0; 32], 0).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn timeouts_and_session_end_delete_unsent_uploads() {
        let root = tmp();
        let mut u = Uploads::new(&root, "c");
        u.start("d", "slow", "s", "a/b", 50_000, [0; 32], 1_000)
            .unwrap();
        u.start("e", "ready", "r", "a/b", 1, sha(b"q"), 1_000)
            .unwrap();
        u.chunk("e", "ready", 0, b"q", 1_000).unwrap();
        assert!(u.sweep(1_000 + UPLOAD_IDLE_MS).is_empty());
        assert_eq!(
            u.sweep(1_001 + UPLOAD_IDLE_MS),
            vec![("d".to_owned(), "slow".to_owned())]
        );
        assert_eq!(
            u.chunk("d", "slow", 0, &[0; ATTACH_CHUNK_BYTES], 0),
            Err(Code::UnknownUpload)
        );
        assert!(root.join("c").join("ready-r").exists());
        u.end();
        assert_eq!(fs::read_dir(root.join("c")).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn leftover_part_files_are_swept() {
        let root = tmp();
        let dir = root.join("old");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("u-a.part"), b"x").unwrap();
        fs::write(dir.join("u-fresh.part"), b"x").unwrap();
        fs::write(dir.join("u-b"), b"x").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        File::options()
            .write(true)
            .open(dir.join("u-a.part"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let _u = Uploads::new(&root, "new");
        assert!(!dir.join("u-a.part").exists());
        assert!(
            dir.join("u-fresh.part").exists(),
            "another chat's live upload stays"
        );
        assert!(dir.join("u-b").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_model_text_lists_attachments_after_the_prompt() {
        let a = PromptAttachment {
            info: AttachmentInfo {
                upload_id: "u".into(),
                name: "a]\nb.png".into(),
                mime: "application/octet-stream".into(),
                size: 3,
                image: true,
            },
            path: PathBuf::from("/s/u-a_b.png"),
            image_mime: Some("image/png"),
        };
        assert_eq!(
            prompt_with_attachments("what is this?", std::slice::from_ref(&a)),
            "what is this?\n\n[attached: a__b.png (image/png, 3 bytes) at /s/u-a_b.png]"
        );
        assert_eq!(
            prompt_with_attachments("", &[a]),
            "[attached: a__b.png (image/png, 3 bytes) at /s/u-a_b.png]"
        );
    }
}

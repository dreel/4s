//! Sample files by content (RFC 0014 phase 5). A pad's sample names the
//! SHA-256 of its file's bytes (`hash`), and a jam's replicas find it by
//! that: a bridge keeps the files it was sent in a blob cache,
//! `<data dir>/blobs/<hash><.ext>` (the extension tells the decoder the
//! format), and fetches the ones it is missing from its authority with
//! `blob.get`, a chunk at a time. Until one is here, the pads that play it
//! are silent (and say they are downloading). The cache has a size cap: the
//! least recently used blobs that no pad plays go first.

use super::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::time::SystemTime;

/// The blob cache's default size cap (`4sd --blob-cache-mb`).
pub const DEFAULT_BLOB_CACHE_MB: f64 = 1024.0;

/// SHA-256 of some bytes, as 64 lowercase hex digits.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// A hash a request names: 64 lowercase hex digits.
pub fn check_hash(hash: &str) -> Result<(), RpcError> {
    if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        Ok(())
    } else {
        Err(RpcError::invalid("a sample's hash is its SHA-256: 64 lowercase hex digits"))
    }
}

/// A file's extension with its dot (`.wav`), or nothing: blobs keep it.
pub fn ext_of(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy())
        .filter(|e| !e.is_empty() && e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default()
}

pub(super) struct Blobs {
    dir: PathBuf,
    /// The cache's size cap, in bytes.
    cap: u64,
    /// A file's SHA-256, by path, while its size and modification time
    /// stay what they were when it was hashed. (A file rewritten in place
    /// at the same size within the file system's time resolution keeps
    /// its old hash here; samples are not edited that way.)
    memo: HashMap<PathBuf, (u64, Option<SystemTime>, String)>,
    /// Blobs a bridge is fetching (hash -> extension), and where it sends
    /// the hashes to fetch (its link's fetcher).
    pub(super) wanted: BTreeMap<String, String>,
    fetch: Option<tokio::sync::mpsc::UnboundedSender<(String, String)>>,
    /// Blobs a bridge gave up on, and why (not asked for again while it
    /// stays in this jam).
    failed: BTreeMap<String, String>,
    /// The largest blob kept or fetched, in bytes.
    max: u64,
}

/// Why a fetched blob was not taken.
pub struct BlobError {
    pub why: String,
    /// The engine was busy: it is kept, and taken on a later try.
    pub busy: bool,
    /// It can never be taken (too large): no more tries.
    pub last: bool,
}

/// Bytes as MB for a message (two decimals: limits under 1 MB show).
pub fn mb(bytes: u64) -> String {
    format!("{:.2} MB", bytes as f64 / 1024.0 / 1024.0)
}

impl Blobs {
    pub(super) fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("blobs"),
            cap: (DEFAULT_BLOB_CACHE_MB * 1024.0 * 1024.0) as u64,
            memo: HashMap::new(),
            wanted: BTreeMap::new(),
            fetch: None,
            failed: BTreeMap::new(),
            max: MAX_UPLOAD_TOTAL_BYTES,
        }
    }

    /// A file's SHA-256 (hashed again only once it changes).
    pub(super) fn hash_file(&mut self, path: &Path) -> Result<String, String> {
        let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let stamp = (meta.len(), meta.modified().ok());
        if let Some((len, time, hash)) = self.memo.get(path)
            && (*len, *time) == stamp
        {
            return Ok(hash.clone());
        }
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let hash = sha256_hex(&bytes);
        if self.memo.len() > 4096 {
            self.memo.clear();
        }
        self.memo.insert(path.to_path_buf(), (stamp.0, stamp.1, hash.clone()));
        Ok(hash)
    }

    /// Where the cache keeps a blob.
    fn path(&self, hash: &str, ext: &str) -> PathBuf {
        self.dir.join(format!("{hash}{ext}"))
    }

    /// The cached file of a blob, if it is here (under any extension).
    pub(super) fn find(&self, hash: &str) -> Option<PathBuf> {
        if check_hash(hash).is_err() {
            return None;
        }
        std::fs::read_dir(&self.dir).ok()?.flatten().map(|e| e.path()).find(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.strip_prefix(hash).is_some_and(|rest| rest.is_empty() || rest.starts_with('.')))
        })
    }

    /// Mark a blob used (the least recently used go first).
    pub(super) fn touch(&self, path: &Path) {
        if let Ok(f) = std::fs::File::options().append(true).open(path) {
            f.set_modified(SystemTime::now()).ok();
        }
    }

    /// Keep a blob's bytes: they must hash to `hash`. Then the cache is
    /// trimmed to its cap, never taking a blob in `keep` (the ones pads
    /// play) or this one.
    pub(super) fn insert(&mut self, hash: &str, ext: &str, bytes: &[u8], keep: &BTreeSet<String>) -> Result<PathBuf, String> {
        check_hash(hash).map_err(|e| e.message)?;
        if bytes.len() as u64 > self.max {
            return Err(format!("{} bytes: over the {} limit", bytes.len(), mb(self.max)));
        }
        let got = sha256_hex(bytes);
        if got != hash {
            return Err(format!("the bytes hash to {got}, not {hash}"));
        }
        let path = self.path(hash, ext);
        if !path.exists() {
            std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
            let tmp = self.dir.join(format!(".{hash}.part"));
            std::fs::write(&tmp, bytes)
                .and_then(|_| std::fs::rename(&tmp, &path))
                .map_err(|e| format!("{}: {e}", path.display()))?;
        }
        self.touch(&path);
        self.trim(keep, hash);
        Ok(path)
    }

    /// Remove the least recently used blobs no pad plays until the cache is
    /// under its cap (what pads play stays, even over it).
    pub(super) fn trim(&mut self, keep: &BTreeSet<String>, also: &str) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return };
        let mut files: Vec<(SystemTime, u64, PathBuf, String)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    return None;
                }
                let meta = e.metadata().ok()?;
                let hash = name.split('.').next().unwrap_or_default().to_string();
                Some((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len(), e.path(), hash))
            })
            .collect();
        let mut total: u64 = files.iter().map(|f| f.1).sum();
        files.sort_by_key(|f| f.0);
        for (_, size, path, hash) in files {
            if total <= self.cap {
                break;
            }
            if keep.contains(&hash) || hash == also {
                continue;
            }
            if std::fs::remove_file(&path).is_ok() {
                tracing::info!("blob cache: evicted {hash} ({size} bytes)");
                total -= size;
            }
        }
        if total > self.cap {
            tracing::warn!("blob cache: {total} bytes, over its {} cap, all of them played by pads", self.cap);
        }
    }

    /// Fetch a blob through the link (once per hash, until it is here).
    pub(super) fn want(&mut self, hash: &str, ext: &str) {
        if self.wanted.contains_key(hash) || self.failed.contains_key(hash) {
            return;
        }
        self.wanted.insert(hash.to_string(), ext.to_string());
        if let Some(tx) = &self.fetch {
            let _ = tx.send((hash.to_string(), ext.to_string()));
        }
    }
}

impl Core {
    /// The blob cache's size cap (`4sd --blob-cache-mb`).
    pub fn set_blob_cache_mb(&mut self, mb: f64) {
        self.blobs.cap = (mb.max(0.0) * 1024.0 * 1024.0) as u64;
    }

    /// The largest blob a bridge fetches (`4sd --blob-max-mb`), at most
    /// the upload limit.
    pub fn set_blob_max_mb(&mut self, mb: f64) {
        self.blobs.max = ((mb.max(0.0) * 1024.0 * 1024.0) as u64).min(MAX_UPLOAD_TOTAL_BYTES);
    }

    pub fn blob_max(&self) -> u64 {
        self.blobs.max
    }

    /// Why a pad's blob will not come, if the bridge gave up on it.
    pub(super) fn blob_unavailable(&self, hash: Option<&str>) -> Option<String> {
        hash.and_then(|h| self.blobs.failed.get(h).cloned())
    }

    /// A bridge gives up on a blob (too large, or it never arrived
    /// intact): its pads stay silent and say why.
    pub fn blob_failed(&mut self, hash: &str, why: &str) {
        tracing::warn!("blob {hash}: {why}; giving up on it");
        self.blobs.wanted.remove(hash);
        self.blobs.failed.insert(hash.to_string(), why.to_string());
        let ids: Vec<String> = self
            .samples
            .iter()
            .filter(|(_, pads)| pads.values().any(|s| s.pending && s.hash.as_deref() == Some(hash)))
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.sampler_changed(&id, "jam");
        }
    }

    /// Where a bridge's link sends the hashes to fetch (none: not a
    /// bridge). Blobs wanted already are sent again (a new link).
    pub fn set_blob_fetch(&mut self, tx: Option<tokio::sync::mpsc::UnboundedSender<(String, String)>>) {
        match &tx {
            Some(tx) => {
                for (h, e) in &self.blobs.wanted {
                    let _ = tx.send((h.clone(), e.clone()));
                }
            }
            // Left: nothing is fetched any more (its pads stay silent).
            None => {
                self.blobs.wanted.clear();
                self.blobs.failed.clear();
            }
        }
        self.blobs.fetch = tx;
    }

    /// Whether a bridge still wants a blob: it was asked for, and a pad
    /// still waits for it (else it is forgotten).
    pub fn blob_still_wanted(&mut self, hash: &str) -> bool {
        let waiting = self.samples.values().flat_map(|p| p.values()).any(|s| s.pending && s.hash.as_deref() == Some(hash));
        if !waiting {
            self.blobs.wanted.remove(hash);
        }
        waiting && self.blobs.wanted.contains_key(hash)
    }

    /// The hashes the pads play (or wait for).
    pub(super) fn played_hashes(&self) -> BTreeSet<String> {
        self.samples.values().flat_map(|pads| pads.values()).filter_map(|s| s.hash.clone()).collect()
    }

    /// A wanted blob already in the cache (it arrived, but the engine was
    /// too busy to take it then): where it is, to read off the lock.
    pub fn blob_cached(&self, hash: &str) -> Option<PathBuf> {
        self.blobs.wanted.contains_key(hash).then(|| self.blobs.find(hash)).flatten()
    }

    /// A blob fetched from the authority: kept (if it hashes right), and
    /// the pads waiting for it get it.
    pub fn blob_arrived(&mut self, hash: &str, bytes: &[u8]) -> Result<(), BlobError> {
        let Some(ext) = self.blobs.wanted.get(hash).cloned() else { return Ok(()) };
        let keep = self.played_hashes();
        let last = bytes.len() as u64 > self.blobs.max;
        let file = self.blobs.insert(hash, &ext, bytes, &keep).map_err(|why| BlobError { why, busy: false, last })?;
        tracing::info!("blob {hash} arrived ({} bytes)", bytes.len());
        let waiting: Vec<(String, u32)> = self
            .samples
            .iter()
            .flat_map(|(id, pads)| pads.iter().filter(|(_, s)| s.pending && s.hash.as_deref() == Some(hash)).map(|(p, _)| (id.clone(), *p)))
            .collect();
        for (id, pad) in waiting {
            let Some(s) = self.samples.get(&id).and_then(|p| p.get(&pad)) else { continue };
            let (shown, region, origin) = (s.path.clone(), s.region(), s.origin.clone());
            if self.in_flight >= RETURN_CAPACITY || self.ensure_room(1).is_err() {
                // Still wanted: the fetcher tries again, from the cache.
                return Err(BlobError { why: format!("kept, but the engine is busy; pad {id}.{pad} waits"), busy: true, last: false });
            }
            match self.cut_sample(&file, region.0, region.1, origin) {
                Ok(mut cut) => {
                    cut.keep_region(region);
                    cut.local = Some(file.clone());
                    cut.path = shown;
                    self.set_sample_unchecked(&id, pad, Some(cut));
                    self.sampler_changed(&id, "jam");
                }
                Err(e) => tracing::warn!("blob {hash}: pad {id}.{pad}: {}", e.message),
            }
        }
        self.blobs.wanted.remove(hash);
        Ok(())
    }

    /// `blob.get`: a chunk of a sample file by its hash, from the blob cache
    /// or a file a pad plays.
    pub(super) fn blob_get(&mut self, p: &BlobGetParams) -> Result<BlobChunk, RpcError> {
        check_hash(&p.hash)?;
        let from_pads: Vec<PathBuf> = self
            .samples
            .values()
            .flat_map(|pads| pads.values())
            .filter(|s| !s.pending && s.hash.as_deref() == Some(p.hash.as_str()))
            .map(|s| s.file().to_path_buf())
            .collect();
        let file = match self.blobs.find(&p.hash) {
            Some(f) => Some(f),
            // A pad's file, if it still has those bytes.
            None => from_pads.into_iter().find(|f| self.blobs.hash_file(f).is_ok_and(|h| h == p.hash)),
        };
        let Some(file) = file else {
            return Err(RpcError::invalid(format!("no sample here has the hash {}", p.hash)));
        };
        use std::io::{Read, Seek, SeekFrom};
        let fail = |e: std::io::Error| RpcError::failed(format!("{}: {e}", file.display()));
        let mut f = std::fs::File::open(&file).map_err(fail)?;
        let size = f.metadata().map_err(fail)?.len();
        if p.offset > size {
            return Err(RpcError::invalid(format!("the sample is {size} bytes")));
        }
        f.seek(SeekFrom::Start(p.offset)).map_err(fail)?;
        let mut buf = Vec::with_capacity(BLOB_CHUNK_BYTES.min((size - p.offset) as usize));
        f.take(BLOB_CHUNK_BYTES as u64).read_to_end(&mut buf).map_err(fail)?;
        Ok(BlobChunk { hash: p.hash.clone(), size, offset: p.offset, data: base64_encode(&buf) })
    }

    /// A bridge's own sample, to send its authority: its bytes, kept in the
    /// blob cache (so the op that loads it finds it here), with its hash.
    pub fn blob_keep_own(&mut self, name: &str, bytes: &[u8]) -> Result<String, String> {
        let hash = sha256_hex(bytes);
        let keep = self.played_hashes();
        self.blobs.insert(&hash, &ext_of(name), bytes, &keep)?;
        Ok(hash)
    }
}

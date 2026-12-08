//! The trusted manifest describes the *bytes* a managed download can publish.
//! Readiness polling remains cheap, including for manually supplied models.
use super::*;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{ErrorKind, Write};
use std::sync::LazyLock;

#[derive(Clone, Deserialize)]
pub(super) struct Pin {
    pub bytes: u64,
    pub sha256: String,
}

impl Pin {
    fn verifies(&self, path: &Path) -> Result<bool, String> {
        match fs::metadata(path) {
            Ok(metadata) if metadata.is_file() && metadata.len() == self.bytes => {
                component_digest_matches(path, &self.sha256).map_err(io_error)
            }
            Ok(_) => Ok(false),
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                Ok(false)
            }
            Err(error) => Err(io_error(error)),
        }
    }
}

fn files_verified(root: &Path, files: &BTreeMap<String, Pin>) -> Result<bool, String> {
    for (name, pin) in files {
        if !pin.verifies(&root.join(name))? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[derive(Clone, Default, Deserialize)]
pub(super) struct Manifest {
    pub payload: Option<Pin>,
    #[serde(default)]
    pub files: BTreeMap<String, Pin>,
}

impl Manifest {
    pub(super) fn transfer_size(&self) -> u64 {
        self.payload
            .as_ref()
            .map_or_else(|| self.files.values().map(|p| p.bytes).sum(), |p| p.bytes)
    }

    pub(super) fn check(&self, def: &ModelDef<'_>) -> Result<(), String> {
        let required = def
            .archive_required_files
            .or(def.component_required_files)
            .unwrap_or_default();
        if self.payload.is_some() != def.component_required_files.is_none()
            || required.iter().any(|file| !self.files.contains_key(*file))
            || (def.archive_required_files.is_none() && required.len() != self.files.len())
            || self.files.values().chain(self.payload.iter()).any(|pin| {
                pin.bytes == 0
                    || pin.sha256.len() != 64
                    || !pin.sha256.bytes().all(|c| c.is_ascii_hexdigit())
            })
        {
            return Err("Incomplete model SHA-256 manifest".into());
        }
        Ok(())
    }

    fn installed(
        &self,
        target: &Path,
        name: &str,
        components: Option<&[&str]>,
        archive: Option<&[&str]>,
    ) -> Result<bool, String> {
        if entry(target)?.is_none() {
            return Ok(false);
        }
        if is_laya_checkpoint(name) {
            let Some(layout) = LayaLayout::detect(name, target) else {
                return Err("Existing Laya checkpoint is incomplete. To download a replacement, delete it first.".into());
            };
            // Older multilingual exports have a distinct layout. Older imports with hosted
            // filenames are indistinguishable from damaged managed bytes on a pin mismatch.
            if (name == LAYA_MULTILINGUAL && layout == LayaLayout::Export)
                || entry(&target.join(LAYA_IMPORT_MARKER))?.is_some_and(|m| m.is_file())
                || files_verified(target, &self.files)?
            {
                return Ok(true);
            }
            return Err("Existing Laya checkpoint differs from the pinned download. To download a replacement, delete it first.".into());
        }
        if components.is_some() || archive.is_some() {
            return files_verified(target, &self.files);
        }
        self.payload
            .as_ref()
            .map_or(Ok(false), |pin| pin.verifies(target))
    }
}

static PINS: LazyLock<BTreeMap<String, Manifest>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("pins.json")).expect("built-in model manifest")
});

pub(super) fn manifest(def: &ModelDef<'_>) -> Result<&'static Manifest, String> {
    PINS.get(def.url)
        .ok_or_else(|| "No pinned download for this model".into())
}

fn io_error(error: std::io::Error) -> String {
    format!("Model storage error: {error}")
}

pub(super) fn entry(path: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(e)),
    }
}

fn plain_dir(metadata: &fs::Metadata) -> bool {
    metadata.is_dir() && !crate::sessions::is_reparse_point(metadata)
}

fn create_plain_dir(path: &Path) -> Result<(), String> {
    if let Err(error) = fs::create_dir(path)
        && (error.kind() != ErrorKind::AlreadyExists
            || !entry(path)?.as_ref().is_some_and(plain_dir))
    {
        return Err(io_error(error));
    }
    Ok(())
}

// Ordinary lookups open only an existing claim, and only in the gap between
// renames. Wait for a live publisher; after a crash the OS releases its lock.
// In either case readers get the canonical path, including for relative links.
pub(crate) fn recover_model_for_read(root: &Path, name: &str) -> Result<(), String> {
    let dir = Workspace::path(root, name);
    let previous = dir.join("previous");
    if !entry(&dir)?.as_ref().is_some_and(plain_dir) || entry(&previous)?.is_none() {
        return Ok(());
    }
    let lock = Workspace::open_lock(&dir, false)?;
    let target = root.join(name);
    // A later download can acquire the claim as soon as publication finishes
    // and hold it across HTTP. Wait only while the canonical path is missing.
    while entry(&target)?.is_none() && entry(&previous)?.is_some() {
        match lock.try_lock() {
            Ok(()) => {
                let workspace = Workspace { dir, _lock: lock };
                if entry(&target)?.is_none() {
                    workspace.recover_previous(&target)?;
                }
                break;
            }
            Err(std::fs::TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
            Err(std::fs::TryLockError::Error(error)) => return Err(io_error(error)),
        }
    }
    Ok(())
}

// Keep the lock inode across invocations. OS locks disappear on process exit.
// Downloads, imports and deletions of the same name share this claim.
pub(super) struct Workspace {
    dir: PathBuf,
    _lock: fs::File,
}

impl Drop for Workspace {
    fn drop(&mut self) {
        // A Unix child between fork and exec can still hold a copy of this
        // file description. Closing our descriptor alone doesn't release it.
        if let Err(error) = self._lock.unlock() {
            log::warn!("Could not release model workspace claim: {}", error.kind());
        }
    }
}

impl Workspace {
    fn path(root: &Path, name: &str) -> PathBuf {
        root.join(format!(".{name}.transfer"))
    }

    pub(super) fn has_partial(root: &Path, name: &str) -> bool {
        let dir = Self::path(root, name);
        fs::symlink_metadata(&dir).is_ok_and(|m| plain_dir(&m))
            && (fs::symlink_metadata(dir.join("ready")).is_ok()
                || Self::partial_files(&dir).is_ok_and(|files| !files.is_empty()))
    }

    fn partial_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
        let mut files = Vec::new();
        for entry in fs::read_dir(dir).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "part")
                && entry.file_type().map_err(io_error)?.is_file()
            {
                files.push(path);
            }
        }
        Ok(files)
    }

    pub(super) fn discard_partials(&self) -> Result<bool, String> {
        let files = Self::partial_files(&self.dir)?;
        for path in &files {
            fs::remove_file(path).map_err(io_error)?;
        }
        Ok(self.discard("ready")? || !files.is_empty())
    }

    fn discard(&self, name: &str) -> Result<bool, String> {
        let path = self.dir.join(name);
        if entry(&path)?.is_none() {
            return Ok(false);
        }
        remove_path(&path)?;
        Ok(true)
    }

    // A killed process can leave any prefix of the component renames in
    // ready/. Keep only pinned regular files and their real parent directories.
    fn verified_stage(
        &self,
        files: &BTreeMap<String, Pin>,
    ) -> Result<std::collections::BTreeSet<PathBuf>, String> {
        let stage = self.dir.join("ready");
        let mut verified = std::collections::BTreeSet::new();
        if let Some(metadata) = entry(&stage)? {
            if plain_dir(&metadata) && !files.is_empty() {
                let pins = files
                    .iter()
                    .map(|(name, pin)| (Path::new(name), pin))
                    .collect();
                retain_verified_files(&stage, Path::new(""), &pins, &mut verified)?;
            } else {
                remove_path(&stage)?;
            }
        }
        Ok(verified)
    }

    fn open_lock(dir: &Path, create: bool) -> Result<fs::File, String> {
        let path = dir.join("lock");
        if entry(&path)?.is_some_and(|m| !m.is_file() || crate::sessions::is_reparse_point(&m)) {
            return Err("Invalid model lock file".into());
        }
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .open(path)
            .map_err(io_error)
    }

    pub(super) fn claim(root: &Path, name: &str) -> Result<Self, String> {
        let dir = Self::path(root, name);
        create_plain_dir(&dir)?;
        let lock = Self::open_lock(&dir, true)?;
        lock.try_lock()
            .map_err(|e| format!("Could not claim model {name}: {e}"))?;
        let ws = Self { dir, _lock: lock };
        ws.recover_previous(&root.join(name))?;
        // Even a tar with every expected file may end in an invalid member.
        // Only a successful unpack gets renamed to ready.
        ws.discard("unpacking")?;
        Ok(ws)
    }

    fn recover_previous(&self, target: &Path) -> Result<(), String> {
        let backup = self.dir.join("previous");
        if entry(&backup)?.is_some() {
            if entry(target)?.is_some() {
                remove_path(&backup)?
            } else {
                fs::rename(backup, target).map_err(io_error)?
            }
        }
        Ok(())
    }

    fn publish_dir(&self, stage: &Path, target: &Path) -> Result<(), String> {
        // Non-empty directories cannot be replaced with rename on all targets.
        // Keep the old entry intact until verification and recover a killed swap.
        let backup = self.dir.join("previous");
        let existing = entry(target)?.is_some();
        if existing {
            fs::rename(target, &backup).map_err(io_error)?
        }
        if let Err(e) = fs::rename(stage, target) {
            if existing {
                fs::rename(&backup, target).map_err(io_error)?
            }
            return Err(format!("Could not publish verified model directory: {e}"));
        }
        if existing && let Err(error) = remove_path(&backup) {
            log::warn!("Model installed; previous entry cleanup will be retried: {error}");
        }
        Ok(())
    }
}

fn retain_verified_files(
    stage: &Path,
    relative: &Path,
    pins: &BTreeMap<&Path, &Pin>,
    verified: &mut std::collections::BTreeSet<PathBuf>,
) -> Result<(), String> {
    for child in fs::read_dir(stage.join(relative)).map_err(io_error)? {
        let child = child.map_err(io_error)?;
        let relative = relative.join(child.file_name());
        let path = child.path();
        let metadata = fs::symlink_metadata(&path).map_err(io_error)?;
        if plain_dir(&metadata)
            && pins
                .keys()
                .any(|name| name.starts_with(&relative) && *name != relative)
        {
            retain_verified_files(stage, &relative, pins, verified)?;
        } else if metadata.is_file()
            && !crate::sessions::is_reparse_point(&metadata)
            && let Some(pin) = pins.get(relative.as_path())
            && pin.verifies(&path)?
        {
            verified.insert(relative);
        } else {
            remove_path(&path)?;
        }
    }
    Ok(())
}

fn partial_len(path: &Path) -> Result<u64, String> {
    match entry(path)? {
        None => Ok(0),
        Some(m) if m.is_file() && !crate::sessions::is_reparse_point(&m) => Ok(m.len()),
        _ => Err("Invalid model partial file".into()),
    }
}

fn space(free: u64, needed: u64) -> Result<(), String> {
    if needed > free {
        Err(format!(
            "Insufficient model storage: need {needed} bytes, {free} available"
        ))
    } else {
        Ok(())
    }
}

fn check_space(dir: &Path, needed: u64) -> Result<(), String> {
    space(
        fs2::available_space(dir.canonicalize().map_err(io_error)?).map_err(io_error)?,
        needed,
    )
}

async fn verified(path: &Path, pin: &Pin) -> Result<bool, String> {
    let (pin, path) = (pin.clone(), path.to_owned());
    download_disk_work(move || pin.verifies(&path)).await
}

fn range_end(header: Option<&str>, offset: u64, total: u64) -> Option<u64> {
    let (range, length) = header?.strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    let last: u64 = last.parse().ok()?;
    (first.parse::<u64>().ok()? == offset
        && offset <= last
        && last < total
        && length.parse::<u64>().ok()? == total)
        .then_some(last + 1)
}

async fn fetch(
    client: &crate::http_client::DownloadClient,
    url: &str,
    pin: &Pin,
    path: &Path,
    mut progress: impl FnMut(u64),
) -> Result<(), String> {
    use reqwest::{StatusCode, header};
    let dir = path.parent().expect("workspace partial");
    let mut offset = partial_len(path)?;
    if offset >= pin.bytes {
        if offset == pin.bytes && verified(path, pin).await? {
            return Ok(());
        }
        tokio::fs::remove_file(path).await.map_err(io_error)?;
        offset = 0;
    }
    let mut can_restart = true;
    let mut resumed = offset != 0;
    loop {
        check_space(dir, pin.bytes - offset)?;
        let response = client
            .get_from(url, offset)
            .await
            .map_err(|e| format!("Download failed: {e}"))?;
        if response.status() == StatusCode::RANGE_NOT_SATISFIABLE && offset > 0 && can_restart {
            // Our pinned size says more bytes remain. Never promote this prefix.
            tokio::fs::remove_file(path).await.map_err(io_error)?;
            offset = 0;
            can_restart = false;
            resumed = false;
            continue;
        }
        let mut response = response
            .error_for_status()
            .map_err(|e| format!("Download failed: {e}"))?;
        if response
            .header(header::CONTENT_ENCODING)
            .is_some_and(|v| !v.eq_ignore_ascii_case("identity"))
        {
            return Err("Unexpected encoding for pinned model bytes".into());
        }
        let end = match response.status() {
            StatusCode::OK if response.header(header::CONTENT_RANGE).is_none() => {
                offset = 0; // Server ignored Range. Replace the prefix.
                can_restart = false;
                resumed = false;
                pin.bytes
            }
            StatusCode::PARTIAL_CONTENT if offset > 0 => {
                range_end(response.header(header::CONTENT_RANGE), offset, pin.bytes)
                    .ok_or("Invalid model Content-Range")?
            }
            _ => return Err("Unexpected model HTTP response".into()),
        };
        if response.content_length().is_some_and(|n| n != end - offset) {
            return Err("Model download verification failed: incorrect response length".into());
        }
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(offset == 0)
            .append(offset != 0)
            .open(path)
            .await
            .map_err(io_error)?;
        let mut file = tokio::io::BufWriter::with_capacity(65536, file);
        let mut buf = [0; 8192];
        loop {
            let read = response.read(&mut buf).await;
            let n = match read {
                Ok(n) => n,
                Err(e) => {
                    file.flush().await.map_err(io_error)?;
                    return Err(format!("Model download read error: {e}"));
                }
            };
            if n == 0 {
                break;
            }
            if n as u64 > end - offset {
                return Err("Model download verification failed: oversized response".into());
            }
            file.write_all(&buf[..n]).await.map_err(io_error)?;
            offset += n as u64;
            progress(offset);
        }
        file.flush().await.map_err(io_error)?;
        drop(file);
        if offset != end {
            return Err("Incomplete model response".into());
        }
        if end < pin.bytes {
            continue;
        }
        if verified(path, pin).await? {
            return Ok(());
        }
        tokio::fs::remove_file(path).await.map_err(io_error)?;
        if !resumed || !can_restart {
            return Err("Model download verification failed: SHA-256 mismatch".into());
        }
        offset = 0;
        can_restart = false;
        resumed = false;
    }
}

fn unpack(archive: &Path, stage: &Path, files: &BTreeMap<String, Pin>) -> Result<(), String> {
    let decoder = bzip2::read::BzDecoder::new(fs::File::open(archive).map_err(io_error)?);
    let mut archive = tar::Archive::new(decoder);
    for item in archive.entries().map_err(io_error)? {
        let mut item = item.map_err(io_error)?;
        if item.header().entry_type().is_dir() {
            continue;
        }
        let path = item.path().map_err(io_error)?;
        // Both releases have a single enclosing directory. Only write to exact
        // paths in the checked-in manifest; create normal files and directories.
        let name = path
            .to_str()
            .and_then(|p| p.split_once('/'))
            .map(|(_, name)| name)
            .ok_or("Invalid model archive path")?;
        let (name, pin) = files
            .get_key_value(name)
            .ok_or("Unexpected model archive member")?;
        if !item.header().entry_type().is_file() || item.size() != pin.bytes {
            return Err("Invalid model archive member".into());
        }
        let dest = stage.join(name);
        fs::create_dir_all(dest.parent().unwrap()).map_err(io_error)?;
        let mut file = fs::File::create_new(&dest).map_err(io_error)?;
        std::io::copy(&mut item, &mut file).map_err(io_error)?;
        file.flush().map_err(io_error)?;
    }
    if !files_verified(stage, files)? {
        return Err("Extracted model SHA-256 verification failed".into());
    }
    Ok(())
}

pub(super) async fn install(
    def: &ModelDef<'_>,
    pins: &Manifest,
    root: &Path,
    mut emit: impl FnMut(&DownloadProgress),
) -> Result<String, String> {
    pins.check(def)?;
    let target = root.join(def.filename);
    let (workspace, cached, staged) = {
        let (root, pins, name, components, archive) = (
            root.to_owned(),
            pins.clone(),
            def.filename,
            def.component_required_files,
            def.archive_required_files,
        );
        download_disk_work(move || {
            let workspace = Workspace::claim(&root, name)?;
            let existing = crate::storage_roots::model_path(&root, name);
            let cached = pins
                .installed(&existing, name, components, archive)?
                .then_some(existing);
            let staged = if cached.is_some() {
                workspace.discard_partials()?;
                Default::default()
            } else {
                let staged = workspace.verified_stage(&pins.files)?;
                if archive.is_some() && staged.len() != pins.files.len() {
                    // Extraction starts in an empty directory from the pinned archive.
                    workspace.discard("ready")?;
                }
                staged
            };
            Ok((workspace, cached, staged))
        })
        .await?
    };
    if let Some(path) = cached {
        return Ok(path.to_string_lossy().into_owned());
    }
    let total = pins.transfer_size();
    let mut done = 0;
    let start = Instant::now();
    let mut throttle = ProgressThrottle::new(PROGRESS_EMIT_INTERVAL);
    let result = async {
        let mut parts = Vec::new();
        let archive = def.archive_required_files.is_some();
        let archive_ready = archive && !staged.is_empty() && staged.len() == pins.files.len();
        let mut archive_part = None;
        let mut needed = if archive && !archive_ready {
            pins.files.values().map(|p| p.bytes).sum()
        } else {
            0
        };
        let items: Vec<_> = match pins.payload.as_ref() {
            Some(pin) => vec![("", pin)],
            None => pins
                .files
                .iter()
                .map(|(name, pin)| (name.as_str(), pin))
                .collect(),
        };
        for (index, (name, pin)) in items.into_iter().enumerate() {
            let part = workspace.dir.join(format!("{index}-{}.part", pin.sha256));
            if archive {
                archive_part = Some(part.clone());
            }
            if archive_ready || staged.contains(Path::new(name)) {
                done += pin.bytes;
                continue;
            }
            needed += pin.bytes.saturating_sub(partial_len(&part)?);
            parts.push((name, pin, part));
        }
        if needed > 0 {
            check_space(&workspace.dir, needed)?;
        }
        let client = std::cell::LazyCell::new(download_client);
        for (name, pin, path) in &parts {
            let url = if name.is_empty() {
                def.url.to_string()
            } else {
                format!("{}/{}", def.url, name)
            };
            fetch(&client, &url, pin, path, |n| {
                if throttle.should_emit(Instant::now()) {
                    emit(&build_progress(
                        def,
                        done + n,
                        total,
                        start.elapsed(),
                        "downloading",
                    ));
                }
            })
            .await?;
            done += pin.bytes;
        }
        let files = pins.files.clone();
        let parts = parts
            .into_iter()
            .map(|(name, _, part)| (name.to_owned(), part))
            .collect::<Vec<_>>();
        // Move the OS claim into the blocking job. Even a cancelled waiter cannot
        // allow another installer to recover the stage while publication is running.
        download_disk_work(move || {
            if files.is_empty() {
                fs::rename(&parts[0].1, &target).map_err(io_error)?;
            } else {
                let stage = workspace.dir.join("ready");
                if let Some(archive) = &archive_part {
                    if !archive_ready {
                        let unpacking = workspace.dir.join("unpacking");
                        fs::create_dir(&unpacking).map_err(io_error)?;
                        check_space(&unpacking, files.values().map(|p| p.bytes).sum())?;
                        unpack(archive, &unpacking, &files)?;
                        fs::rename(unpacking, &stage).map_err(io_error)?;
                    }
                } else {
                    create_plain_dir(&stage)?;
                    for (name, part) in &parts {
                        let dest = stage.join(name);
                        fs::create_dir_all(dest.parent().unwrap()).map_err(io_error)?;
                        fs::rename(part, dest).map_err(io_error)?;
                    }
                }
                workspace.publish_dir(&stage, &target)?;
                if let Some(archive) = archive_part
                    && let Err(error) = fs::remove_file(archive)
                    && error.kind() != ErrorKind::NotFound
                {
                    log::warn!(
                        "Could not remove verified model archive after installation: {}",
                        error.kind()
                    );
                }
            }
            Ok(target.to_string_lossy().into_owned())
        })
        .await
    }
    .await;
    emit(&build_progress(
        def,
        done,
        total,
        start.elapsed(),
        if result.is_ok() { "complete" } else { "error" },
    ));
    result
}

#[cfg(all(test, unix))]
mod lock_tests {
    use super::*;

    #[test]
    fn released_claim_can_be_reacquired_with_an_inherited_descriptor() {
        let root =
            crate::storage_roots::test_root::process_root().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&root).unwrap();
        let claim = Workspace::claim(&root, "fixture").unwrap();
        let inherited = claim._lock.try_clone().unwrap();
        assert!(Workspace::claim(&root, "fixture").is_err());
        drop(claim);

        let next = Workspace::claim(&root, "fixture").unwrap();
        drop(inherited);
        assert!(Workspace::claim(&root, "fixture").is_err());
        drop(next);
        fs::remove_dir_all(&root).unwrap();
    }
}

use crate::{
    operations::{
        WorkingCopy, check_repository, hash, read, stamp, text, verify_absent, write_file,
    },
    *,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
};

const STASH_LIMIT: usize = 512 * 1024 * 1024;
const MANIFEST_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Debug)]
struct BackupFailure;

impl std::fmt::Display for BackupFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Could not save the stash")
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    item: StashItem,
    base: Option<String>,
    local: Option<String>,
    original: Properties,
    properties: Properties,
    moved_from: Option<PathBuf>,
    changelist: String,
}

impl Record {
    fn verify(&self, directory: &Path) -> Result<()> {
        for digest in self.base.iter().chain(
            self.local
                .iter()
                .filter(|value| Some(*value) != self.base.as_ref()),
        ) {
            ensure!(
                hash_file(&target_path(directory, Path::new(digest))?)? == *digest,
                "Damaged stash data in {}",
                directory.display()
            );
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StashPurpose {
    Manual,
    Automatic,
    Recovery,
}

enum ManifestTarget<'a> {
    Save(&'a Path),
    Preview,
    VerifyDiscard,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u32,
    // Old manifests do not distinguish manual stashes from recovery copies.
    #[serde(default)]
    manual: bool,
    repository_uuid: String,
    repository_url: String,
    message: String,
    revision: i32,
    created: u64,
    records: Vec<Record>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    move_digest: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    copy_sources: BTreeMap<PathBuf, StashCopy>,
}

impl Manifest {
    fn copy_root(&self, path: &Path) -> Option<&PathBuf> {
        path.ancestors().find_map(|parent| {
            self.copy_sources
                .get_key_value(parent)
                .map(|(root, _)| root)
        })
    }

    fn validate_paths(&self, root: &Path) -> Result<()> {
        if self.version == 3 && self.move_digest.is_none() && !self.copy_sources.is_empty() {
            let records = self
                .records
                .iter()
                .map(|record| (&record.item.path, record.item.directory))
                .collect::<BTreeMap<_, _>>();
            for (path, source) in &self.copy_sources {
                ensure!(
                    !path.as_os_str().is_empty()
                        && !path
                            .ancestors()
                            .skip(1)
                            .any(|parent| self.copy_sources.contains_key(parent))
                        && !source.repository_path.is_empty()
                        && !source.repository_path.starts_with('/')
                        && !source.repository_path.chars().any(char::is_control)
                        && source.revision > 0
                        && records.contains_key(path),
                    "Invalid stash copy source"
                );
                repository_url(&self.repository_url, &source.repository_path)?;
            }
            for path in records.keys().copied() {
                if self.copy_root(path).is_some_and(|root| root != path) {
                    ensure!(
                        path.parent().is_some_and(|parent| records.get(&parent.to_path_buf()) == Some(&true)),
                        "Missing copied parent folder"
                    );
                }
            }
        } else if self.version == 2 && self.move_digest.is_some() && self.copy_sources.is_empty() {
            let [source, destination] = self.records.as_slice() else {
                bail!("Invalid move stash")
            };
            ensure!(
                source.item.path != destination.item.path
                    && source.item.state == State::Deleted
                    && destination.item.state == State::Added
                    && source.item.directory == destination.item.directory
                    && source.moved_from.is_none()
                    && destination.moved_from.as_ref() == Some(&source.item.path)
                    && !destination.item.path.starts_with(&source.item.path)
                    && !source.item.path.starts_with(&destination.item.path),
                "Invalid move stash"
            );
        } else {
            ensure!(
                self.version == 1
                    && self.move_digest.is_none()
                    && self.copy_sources.is_empty()
                    && !self.records.is_empty(),
                "Unknown or empty stash"
            );
        }
        let mut paths = BTreeSet::new();
        for record in &self.records {
            let path = &record.item.path;
            ensure!(
                !path.is_absolute()
                    && relative_path(root, path)? == *path
                    && (self.move_digest.is_some() || paths.insert(path_key(path))),
                "Invalid stash path {}",
                path.display()
            );
            if let Some(source) = &record.moved_from {
                ensure!(
                    !source.is_absolute()
                        && !source.as_os_str().is_empty()
                        && relative_path(root, source)? == *source,
                    "Invalid move"
                );
            }
            ensure!(
                !path.as_os_str().is_empty()
                    || (record.item.directory
                        && record.item.state == State::Modified
                        && record.local.is_none()
                        && record.base.is_none()
                        && record.moved_from.is_none()),
                "Cannot overwrite the root"
            );
            ensure!(
                matches!(
                    record.item.state,
                    State::Modified
                        | State::Added
                        | State::Replaced
                        | State::Unversioned
                        | State::Missing
                        | State::Deleted
                ),
                "Unsupported stash record"
            );
        }
        Ok(())
    }

    fn validate(&self, root: &Path) -> Result<()> {
        self.validate_paths(root)?;
        for record in &self.records {
            let path = &record.item.path;
            let content = (record.base.is_some(), record.local.is_some());
            let valid = match record.item.state {
                state if self.copy_root(path).is_some() => {
                    state == State::Added
                        && record.moved_from.is_none()
                        && content == (!record.item.directory, !record.item.directory)
                }
                State::Replaced => {
                    !record.item.directory
                        && record.moved_from.is_none()
                        && content == (false, true)
                }
                _ if record.item.directory => content == (false, false),
                State::Added | State::Unversioned => content == (false, true),
                State::Deleted | State::Missing => content == (true, false),
                State::Modified => content.0 == content.1,
                _ => false,
            };
            ensure!(valid, "Incomplete stash data for {}", path.display());
            for digest in record.base.iter().chain(record.local.iter()) {
                ensure!(
                    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
                    "Invalid stash digest"
                );
            }
        }
        Ok(())
    }

    fn summary(&self, directory: &Path) -> Result<StashSummary> {
        let mut size = 0;
        for file in fs::read_dir(directory)? {
            size += file?.metadata()?.len();
        }
        Ok(StashSummary {
            manual: self.manual,
            id: directory
                .file_name()
                .context("No stash ID")?
                .to_string_lossy()
                .into_owned(),
            message: self.message.clone(),
            created_millis: self.created,
            revision: self.revision,
            copy_sources: self.copy_sources.clone(),
            size,
            items: self
                .records
                .iter()
                .map(|record| record.item.clone())
                .collect(),
            move_partners: self
                .records
                .iter()
                .filter_map(|record| Some((record.moved_from.as_ref()?, &record.item.path)))
                .flat_map(|(source, destination)| {
                    [
                        (source.clone(), destination.clone()),
                        (destination.clone(), source.clone()),
                    ]
                })
                .collect(),
        })
    }

    fn save(&self, directory: &Path) -> Result<()> {
        let serialized = serde_json::to_vec(self)?;
        ensure!(
            serialized.len() <= MANIFEST_LIMIT,
            "Too many items or properties for one stash"
        );
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(hash(&serialized).as_bytes())?;
        file.write_all(b"\n")?;
        file.write_all(&serialized)?;
        file.as_file().sync_all()?;
        file.persist(directory.join("manifest"))?;
        Ok(())
    }

    fn load(directory: &Path, root: &Path) -> Result<Self> {
        ensure!(
            !paths::is_link(&fs::symlink_metadata(directory)?),
            "Stash folders cannot be links"
        );
        let file = target_path(directory, Path::new("manifest"))?;
        let data = read(&file, MANIFEST_LIMIT + 65)?;
        let (digest, data) = data.split_at_checked(65).context("Incomplete stash")?;
        ensure!(
            digest == format!("{}\n", hash(data)).as_bytes(),
            "Damaged stash manifest"
        );
        let manifest: Manifest = serde_json::from_slice(data)?;
        manifest.validate(root)?;
        Ok(manifest)
    }

    fn verify(&self, directory: &Path) -> Result<()> {
        for record in &self.records {
            record.verify(directory)?;
        }
        Ok(())
    }
}

fn put(directory: &Path, bytes: &[u8]) -> Result<String> {
    let digest = hash(bytes);
    let file = directory.join(&digest);
    if !file.try_exists()? {
        let mut output = fs::File::create_new(file)?;
        output.write_all(bytes)?;
        output.sync_all()?;
    }
    Ok(digest)
}

fn hash_file(path: &Path) -> Result<String> {
    let mut source = fs::File::open(path)?;
    let mut digest = Sha256::new();
    std::io::copy(&mut source, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}

fn hash_base(client: &mut Client<'_>, path: &Path) -> Result<String> {
    let mut digest = Sha256::new();
    client.cat_chunks(text(path)?, Revision::Base, |data| {
        digest.update(data);
        true
    })?;
    Ok(format!("{:x}", digest.finalize()))
}

fn copy_blob(source: &Path, destination: &Path, digest: &str) -> Result<()> {
    let path = target_path(destination, Path::new(digest))?;
    if !path.try_exists()? {
        let mut output = fs::File::create_new(&path)?;
        std::io::copy(&mut fs::File::open(source)?, &mut output)?;
        output.sync_all()?;
        ensure!(
            hash_file(&path)? == digest,
            "Contents changed at {}",
            source.display()
        );
    }
    Ok(())
}

fn blob(directory: &Path, digest: Option<&String>, limit: usize) -> Result<Option<Vec<u8>>> {
    let Some(digest) = digest else {
        return Ok(None);
    };
    let path = target_path(directory, Path::new(digest))?;
    let data = read(&path, limit)?;
    ensure!(
        hash(&data) == *digest,
        "Damaged stash data in {}",
        directory.display()
    );
    Ok(Some(data))
}

fn merge_bytes(base: &[u8], local: &[u8], stashed: &[u8]) -> Result<Vec<u8>> {
    if local == base || local == stashed {
        return Ok(stashed.to_vec());
    }
    if stashed == base {
        return Ok(local.to_vec());
    }
    let (Document::Text(base), Document::Text(local), Document::Text(stashed)) =
        (decode(base), decode(local), decode(stashed))
    else {
        bail!("Binary files have diverged");
    };
    ensure!(
        local.encoding == base.encoding
            && local.encoding == stashed.encoding
            && base.bom == local.bom
            && local.bom == stashed.bom,
        "Text encoding changed"
    );
    let merged = diffy::merge(&base.text, &local.text, &stashed.text)
        .map_err(|_| anyhow::anyhow!("Overlapping changes"))?;
    local.encode(&merged)
}

fn merge_properties(
    base: &Properties,
    current: &Properties,
    stored: &Properties,
) -> Result<Properties> {
    let mut result = current.clone();
    for key in base.keys().chain(stored.keys()) {
        if base.get(key) == stored.get(key) {
            continue;
        }
        ensure!(
            current.get(key) == base.get(key) || current.get(key) == stored.get(key),
            "Conflicting property {key}"
        );
        if let Some(value) = stored.get(key) {
            result.insert(key.clone(), value.clone());
        } else {
            result.remove(key);
        }
    }
    Ok(result)
}

pub(crate) fn set_properties(
    client: &mut Client<'_>,
    path: &Path,
    before: &Properties,
    after: &Properties,
) -> Result<()> {
    for key in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
        if before.get(key) != after.get(key) {
            client.set_property(path, key, after.get(key).map(Vec::as_slice))?;
        }
    }
    Ok(())
}

fn recover_replacement(client: &mut Client<'_>, path: &Path, record: &Record) -> Result<()> {
    let current = client
        .status(path, Depth::Empty, true, false, true)?
        .into_iter()
        .find(|entry| entry.path == path)
        .context("Missing replacement path")?;
    let saved = record.local.as_ref().context("Missing replacement data")?;
    ensure!(
        current.versioned
            && !current.external
            && !current.switched
            && current.conflict.is_none()
            && !current.copied
            && !current.directory
            && current.partner().is_none()
            && hash(&read(path, STASH_LIMIT)?) == *saved
            && (current.changelist.is_empty() || current.changelist == record.changelist),
        "Replacement changed at {}. Inspect the stashed file first.",
        path.display()
    );
    let target = text(path)?;
    match current.state {
        State::Replaced => {
            ensure!(
                client.properties(target, Revision::Working)? == record.properties,
                "Replacement properties changed"
            );
        }
        State::Normal | State::Modified | State::Deleted => {
            if current.state != State::Deleted {
                ensure!(
                    client.properties(target, Revision::Working)?
                        == client.properties(target, Revision::Base)?,
                    "The working copy has new property changes"
                );
                client.delete(&[path.to_owned()], false, true)?;
                client.check_notifications()?;
            }
            client.add(path, Depth::Empty)?;
            let automatic = client.properties(target, Revision::Working)?;
            set_properties(client, path, &automatic, &record.properties)?;
        }
        _ => bail!("Replacement scheduling changed at {}", path.display()),
    }
    if !record.changelist.is_empty() {
        client.changelist(&[path.to_owned()], Some(&record.changelist))?;
    }
    Ok(())
}

impl WorkingCopy<'_> {
    fn stash_directory(&self) -> Result<PathBuf> {
        let directory = self
            .storage
            .join("stashes")
            .join(hash(path_key(&self.root).as_bytes()));
        ensure!(
            !directory.starts_with(&self.root),
            "Stash storage must be outside the working copy"
        );
        fs::create_dir_all(&directory)?;
        ensure!(
            !normalize(&directory.canonicalize()?).starts_with(&self.root),
            "Unsafe stash location"
        );
        Ok(directory)
    }

    fn load_stash(&self, id: &str) -> Result<(PathBuf, Manifest)> {
        ensure!(
            !id.is_empty()
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
            "Invalid stash ID"
        );
        let directory = self.stash_directory()?.join(id);
        let manifest = Manifest::load(&directory, &self.root)?;
        ensure!(
            manifest.repository_uuid == self.info.repository_uuid
                && manifest.repository_url == self.info.url,
            "This stash belongs to a different repository or branch"
        );
        Ok((directory, manifest))
    }

    fn install_stash(
        &self,
        pending: tempfile::TempDir,
        manifest: &Manifest,
    ) -> Result<(PathBuf, Manifest)> {
        manifest.validate(&self.root)?;
        manifest.save(pending.path())?;
        let stored = Manifest::load(pending.path(), &self.root)?;
        stored.verify(pending.path())?;
        let suffix = pending
            .path()
            .file_name()
            .context("Missing stash folder")?
            .to_string_lossy()
            .replace('.', "");
        let target = self
            .stash_directory()?
            .join(format!("{}-{suffix}", now_millis()));
        fs::rename(pending.path(), &target)?;
        drop(pending.keep());
        Ok((target, stored))
    }

    fn save_entries(
        &mut self,
        entries: &[Entry],
        message: String,
        purpose: StashPurpose,
        move_digest: Option<[u8; 32]>,
        copy_sources: BTreeMap<PathBuf, StashCopy>,
    ) -> Result<(PathBuf, Manifest)> {
        ensure!(!entries.is_empty(), "No changes selected");
        let pending = tempfile::tempdir_in(self.stash_directory()?)?;
        let manifest = self.collect_manifest(
            entries,
            message,
            purpose,
            move_digest,
            copy_sources,
            ManifestTarget::Save(pending.path()),
        )?;
        self.install_stash(pending, &manifest)
    }

    fn collect_manifest(
        &mut self,
        entries: &[Entry],
        message: String,
        purpose: StashPurpose,
        move_digest: Option<[u8; 32]>,
        copy_sources: BTreeMap<PathBuf, StashCopy>,
        target: ManifestTarget<'_>,
    ) -> Result<Manifest> {
        let backup = purpose == StashPurpose::Recovery;
        let preview = matches!(target, ManifestTarget::Preview);
        let storage = match target {
            ManifestTarget::Save(path) => Some(path),
            ManifestTarget::Preview | ManifestTarget::VerifyDiscard => None,
        };
        let mut records = Vec::new();
        for entry in entries {
            self.client.check_cancelled()?;
            let path = self.target(&entry.path)?;
            ensure!(
                !entry.external && !entry.switched && (backup || entry.conflict.is_none()),
                "Cannot stash conflicted, switched or external items"
            );
            let relative = relative_path(&self.root, &path)?;
            let copied = relative
                .ancestors()
                .any(|parent| copy_sources.contains_key(parent));
            let state = match entry.state {
                _ if copied => State::Added,
                State::Replaced if !backup && !entry.copied && !entry.directory => {
                    ensure!(
                        self.client.replaces_file(&path)?,
                        "Cannot safely stash a file replacing a directory at {}",
                        path.display()
                    );
                    State::Replaced
                }
                State::Modified
                | State::Merged
                | State::Replaced
                | State::Conflicted
                | State::Normal
                    if backup || entry.changed() =>
                {
                    State::Modified
                }
                State::Deleted if path.is_file() && entry.moved_to.is_none() => State::Modified,
                State::Added | State::Deleted | State::Missing | State::Unversioned => entry.state,
                _ => bail!("Cannot stash {}", path.display()),
            };
            let has_base =
                copied || !matches!(state, State::Added | State::Unversioned | State::Replaced);
            let has_local = !matches!(state, State::Deleted | State::Missing);
            // Unedited copied assets need no in-memory merge. Keep a full
            // offline blob even for files above the merge size limit.
            let pristine = if (storage.is_some() || preview) && copied && !entry.directory {
                let digest = hash_base(&mut self.client, &path)?;
                if hash_file(&path)? == digest {
                    if let Some(storage) = storage {
                        copy_blob(&path, storage, &digest)?;
                    }
                    Some(digest)
                } else {
                    None
                }
            } else {
                None
            };
            if preview && pristine.is_none() && has_local && !entry.directory {
                ensure!(
                    fs::metadata(&path)?.len() <= STASH_LIMIT as u64,
                    "File exceeds the stash limit (512 MiB): {}",
                    path.display()
                );
            }
            let base = if pristine.is_some() {
                pristine.clone()
            } else if preview && has_base && !entry.directory {
                let mut length = 0usize;
                let mut digest = Sha256::new();
                self.client
                    .cat_chunks(text(&path)?, Revision::Base, |data| {
                        length = length.saturating_add(data.len());
                        digest.update(data);
                        length <= STASH_LIMIT
                    })
                    .with_context(|| {
                        format!("Cannot back up BASE (512 MiB limit): {}", path.display())
                    })?;
                ensure!(
                    length <= STASH_LIMIT,
                    "BASE exceeds the stash limit (512 MiB): {}",
                    path.display()
                );
                Some(format!("{:x}", digest.finalize()))
            } else if let Some(storage) = storage
                && has_base
                && !entry.directory
            {
                Some(put(
                    storage,
                    &self.client.cat(text(&path)?, Revision::Base, STASH_LIMIT)?,
                )?)
            } else {
                None
            };
            let local = if pristine.is_some() {
                pristine
            } else if has_local && !entry.directory {
                Some(match storage {
                    Some(storage) => put(storage, &read(&path, STASH_LIMIT)?)?,
                    None => hash_file(&path)?,
                })
            } else {
                None
            };
            let original =
                if has_base && (storage.is_some() || preview || entry.state == State::Missing) {
                    self.client.properties(text(&path)?, Revision::Base)?
                } else {
                    Properties::new()
                };
            if entry.state == State::Missing {
                ensure!(
                    !entry.properties.changed()
                        && self.client.properties(text(&path)?, Revision::Working)? == original,
                    "The missing item {} has property changes. Restore it before stashing.",
                    path.display()
                );
            }
            let properties =
                if has_local && state != State::Unversioned && entry.state != State::Deleted {
                    self.client.properties(text(&path)?, Revision::Working)?
                } else if state == State::Modified {
                    original.clone()
                } else {
                    Properties::new()
                };
            let item = StashItem {
                path: relative,
                directory: entry.directory,
                state,
            };
            records.push(Record {
                item,
                base,
                local,
                original,
                properties,
                moved_from: entry
                    .moved_from
                    .as_ref()
                    .map(|path| relative_path(&self.root, path))
                    .transpose()?,
                changelist: entry.changelist.clone(),
            });
        }
        let manifest = Manifest {
            manual: purpose == StashPurpose::Manual,
            version: if !copy_sources.is_empty() {
                3
            } else if move_digest.is_some() {
                2
            } else {
                1
            },
            copy_sources,
            move_digest,
            repository_uuid: self.info.repository_uuid.clone(),
            repository_url: self.info.url.clone(),
            message,
            revision: self.info.revision,
            created: now_millis(),
            records,
        };
        Ok(manifest)
    }

    pub fn backup_files(&mut self, entries: &[Entry], message: &str) -> Result<()> {
        if !entries.is_empty() {
            self.save_entries(
                entries,
                message.into(),
                StashPurpose::Recovery,
                None,
                BTreeMap::new(),
            )?;
        }
        Ok(())
    }

    pub fn backup_scheduling(&mut self, entries: &mut [Entry]) -> Result<()> {
        let message = "Before cancelling scheduling";
        if !entries.iter().any(|entry| entry.state == State::Replaced) {
            return self.backup_files(entries, message);
        }
        ensure!(
            entries
                .iter()
                .filter(|entry| entry.state == State::Replaced)
                .all(|entry| !entry.copied && !entry.directory && entry.partner().is_none()),
            "Cannot unstage a copied replacement or replaced directory safely"
        );
        let (directory, mut manifest) = self.save_entries(
            entries,
            message.into(),
            StashPurpose::Automatic,
            None,
            BTreeMap::new(),
        )?;
        self.verify_selection(entries)?;
        self.capture_replacement_bases(&directory, &mut manifest, entries)
            .with_context(|| {
                format!(
                    "Backup saved in {}. Review SVN scheduling.",
                    directory.display()
                )
            })
    }

    fn clean_move_digest(&mut self, source: &Path, working: &Path) -> Result<[u8; 32]> {
        let mut entries = self
            .client
            .status(working, Depth::Infinity, true, false, true)?;
        self.client.check_notifications()?;
        ensure!(
            entries.iter().any(|entry| entry.path == working),
            "Missing move root"
        );
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        let mut digest = Sha256::new();
        for entry in entries {
            self.client.check_cancelled()?;
            let path = self.target(&entry.path)?;
            let relative = path.strip_prefix(working)?;
            let base = if relative.as_os_str().is_empty() {
                source.to_owned()
            } else {
                self.target(&source.join(relative))?
            };
            let root_move = source != working && path == working;
            ensure!(
                entry.versioned
                    && !entry.external
                    && !entry.switched
                    && !entry.sparse
                    && entry.conflict.is_none()
                    && !entry.properties.changed()
                    && if root_move {
                        entry.state == State::Added && entry.moved_from.as_deref() == Some(source)
                    } else {
                        entry.state == State::Normal && entry.partner().is_none()
                    },
                "Only a clean move can be saved separately. Review {} first.",
                path.display()
            );
            let properties = self.client.properties(text(&path)?, Revision::Working)?;
            ensure!(
                self.client.properties(text(&base)?, Revision::Base)? == properties,
                "Properties changed at {}",
                path.display()
            );
            let contents = (!entry.directory)
                .then(|| self.verified_digest(&base, &path))
                .transpose()?;
            digest.update(serde_json::to_vec(&(relative, contents, properties))?);
        }
        Ok(digest.finalize().into())
    }

    fn prepare_clean_move(
        &mut self,
        selection: &[Entry],
        destination: &Entry,
        unlock: bool,
    ) -> Result<([Entry; 2], [u8; 32])> {
        let original = destination
            .moved_from
            .as_ref()
            .context("Missing move source")?;
        let source = selection
            .iter()
            .find(|entry| entry.path == *original)
            .context("Select both sides of the move")?;
        ensure!(
            source.state == State::Deleted
                && source.moved_to.as_ref() == Some(&destination.path)
                && source.conflict.is_none()
                && !source.copied
                && selection.iter().all(|entry| entry.path == destination.path
                    || (entry.state == State::Deleted && entry.path.starts_with(original))),
            "Stash the folder or case-only move separately from other changes"
        );
        ensure!(
            !unlock || selection.iter().all(|entry| entry.local_lock.is_none()),
            "Release locks separately for this move"
        );
        let source_path = self.target(original)?;
        let target = self.target(&destination.path)?;
        ensure!(
            !source_path.try_exists()?
                || (path_key(&source_path) == path_key(&target)
                    && source_path.canonicalize()? == target.canonicalize()?),
            "Move source was recreated"
        );
        let entries = [source.clone(), destination.clone()];
        let digest = self.clean_move_digest(&source_path, &target)?;
        Ok((entries, digest))
    }

    fn stash_clean_move(
        &mut self,
        selection: &[Entry],
        destination: &Entry,
        message: String,
        unlock: bool,
        purpose: StashPurpose,
    ) -> Result<StashSummary> {
        let (entries, digest) = self.prepare_clean_move(selection, destination, unlock)?;
        let [source, destination] = &entries;
        let (directory, manifest) = self
            .save_entries(&entries, message, purpose, Some(digest), BTreeMap::new())
            .context(BackupFailure)?;
        let summary = manifest.summary(&directory)?;
        self.verify_selection(&entries)?;
        self.client.check_cancelled()?;
        // Reversing the original move cancels its scheduling without deleting a
        // directory or replacing the working files with pristine SVN copies.
        self.client
            .rename(&destination.path, &source.path, false)
            .with_context(|| {
                format!("Stash {} saved. Review the working copy move.", summary.id)
            })?;
        Ok(summary)
    }

    fn restore_clean_move(&mut self, old: &Record, new: &Record, expected: [u8; 32]) -> Result<()> {
        let source = self.target(&old.item.path)?;
        let destination = self.target(&new.item.path)?;
        ensure!(
            source != self.root && destination != self.root,
            "Cannot move a working copy"
        );
        let current = self.local_entry(&source)?.context("Missing move source")?;
        if current.state == State::Deleted && current.moved_to.as_ref() == Some(&destination) {
            ensure!(
                self.clean_move_digest(&source, &destination)? == expected,
                "Move target changed"
            );
            return Ok(());
        }
        ensure!(
            current.versioned
                && !current.copied
                && current.state == State::Normal
                && current.directory == old.item.directory,
            "Move source changed"
        );
        let case_only = path_key(&source) == path_key(&destination);
        ensure!(
            !destination.try_exists()?
                || (case_only && source.canonicalize()? == destination.canonicalize()?),
            "Destination already exists at {}",
            destination.display()
        );
        let parent = destination.parent().context("Missing destination folder")?;
        ensure!(
            self.local_entry(parent)?
                .is_some_and(|entry| entry.versioned
                    && entry.directory
                    && entry.conflict.is_none()
                    && !entry.copied
                    && matches!(entry.state, State::Normal | State::Modified)),
            "Restore a clean destination folder first"
        );
        ensure!(
            !self
                .client
                .status(parent, Depth::Children, true, false, true)?
                .iter()
                .any(|other| other.path != source
                    && other.versioned
                    && path_key(&other.path) == path_key(&destination)),
            "Destination already under SVN control"
        );
        ensure!(
            self.clean_move_digest(&source, &source)? == expected,
            "Move source changed since this stash was saved"
        );
        self.client.rename(&source, &destination, false)
    }

    fn copy_source(&mut self, path: &Path) -> Result<StashCopy> {
        let info = self.client.info(text(path)?, Revision::Unspecified)?;
        let (url, revision) = info.copy_from.context("Missing copy history")?;
        self.stash_origin(&url, revision)
    }

    fn stash_origin(&self, url: &str, revision: i32) -> Result<StashCopy> {
        check_repository(&self.info.repository_root, url)?;
        let relative = url
            .strip_prefix(self.info.repository_root.trim_end_matches('/'))
            .and_then(|rest| rest.strip_prefix('/'))
            .context("Copy source is outside this repository")?;
        Ok(StashCopy {
            repository_path: percent_encoding::percent_decode_str(relative)
                .decode_utf8()?
                .into_owned(),
            revision,
        })
    }

    fn expand_copies(&mut self, entries: &mut Vec<Entry>) -> Result<BTreeMap<PathBuf, StashCopy>> {
        let mut sources = BTreeMap::new();
        let selected = entries
            .iter()
            .map(|entry| &entry.path)
            .collect::<BTreeSet<_>>();
        let mut children = Vec::new();
        for root in entries.iter().filter(|entry| {
            entry.copied && entry.state == State::Added && entry.partner().is_none()
        }) {
            self.client.check_cancelled()?;
            let path = self.target(&root.path)?;
            let (url, revision) = root
                .copy_from
                .as_ref()
                .context("Refresh to review the copy source")?;
            sources.insert(
                relative_path(&self.root, &path)?,
                self.stash_origin(url, *revision)?,
            );
            if !root.directory {
                continue;
            }
            let tree = self
                .client
                .status(&path, Depth::Infinity, true, false, true)?;
            self.client.check_notifications()?;
            for mut entry in tree {
                if entry.path == path {
                    continue;
                }
                ensure!(
                    entry.path.starts_with(&path)
                        && entry.versioned
                        && entry.copied
                        && !entry.external
                        && !entry.switched
                        && entry.conflict.is_none()
                        && !entry.sparse
                        && matches!(entry.state, State::Normal | State::Modified)
                        && entry.partner().is_none(),
                    "Resolve nested schedules or unversioned items in the copy before stashing {}",
                    entry.path.display()
                );
                if !selected.contains(&entry.path) {
                    ensure!(
                        !entry.changed(),
                        "Select changes inside the copy, including {}",
                        entry.path.display()
                    );
                    self.target(&entry.path)?;
                    stamp(&mut entry)?;
                    children.push(entry);
                }
            }
        }
        children.sort_by(|left, right| left.path.cmp(&right.path));
        entries.extend(children);
        Ok(sources)
    }

    pub fn discard_changes(
        &mut self,
        selection: Vec<Entry>,
        unlock: bool,
        confirmed: Option<String>,
    ) -> Result<Reply> {
        let failure = if confirmed.is_none() {
            match self.create_stash(
                &selection,
                "Backup before discard".into(),
                unlock,
                StashPurpose::Automatic,
            ) {
                Ok(stash) => {
                    return Ok(Reply::Completed(format!(
                        "Changes discarded. Backup saved as {}",
                        stash.id
                    )));
                }
                Err(error) if error.is::<BackupFailure>() => Some(format!("{error:#}")),
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        self.client.check_cancelled()?;
        self.verify_selection(&selection)?;
        let (entries, manifest, clean_move) =
            if let Some(destination) = Self::clean_move_destination(&selection) {
                let (entries, digest) = self.prepare_clean_move(&selection, destination, unlock)?;
                (entries.to_vec(), None, Some(digest))
            } else {
                let (entries, sources) = self.prepare_discard(&selection, unlock)?;
                let mut manifest = self
                    .collect_manifest(
                        &entries,
                        String::new(),
                        StashPurpose::Automatic,
                        None,
                        sources,
                        ManifestTarget::VerifyDiscard,
                    )
                    .with_context(|| {
                        failure
                            .clone()
                            .unwrap_or_else(|| "Could not verify discard targets".into())
                    })?;
                manifest.validate_paths(&self.root)?;
                // The confirmation covers working content and properties, independent of creation time.
                manifest.created = 0;
                (entries, Some(manifest), None)
            };
        self.verify_selection(&entries)?;
        let fingerprint = hash(&serde_json::to_vec(&(
            &self.root,
            &self.info.repository_uuid,
            &self.info.url,
            unlock,
            &entries,
            &manifest,
            clean_move,
        ))?);
        self.client.check_cancelled()?;
        if let Some(error) = failure {
            return Ok(Reply::DiscardBackupFailed {
                error,
                selection,
                fingerprint,
            });
        }
        ensure!(
            confirmed.as_ref() == Some(&fingerprint),
            "Changes no longer match the discard confirmation. Refresh and review them again."
        );
        if let Some(manifest) = manifest {
            self.discard_saved(None, &manifest, &entries, unlock)?;
        } else if let [source, destination] = entries.as_slice() {
            self.client.rename(&destination.path, &source.path, false)?;
        } else {
            bail!("Missing move targets");
        }
        Ok(Reply::Completed(
            "Changes discarded without a backup stash.".into(),
        ))
    }

    fn clean_move_destination(selection: &[Entry]) -> Option<&Entry> {
        selection.iter().find(|entry| {
            entry
                .moved_from
                .as_deref()
                .is_some_and(|source| entry.directory || path_key(source) == path_key(&entry.path))
        })
    }

    pub(crate) fn update_fingerprint(
        &mut self,
        entries: &[Entry],
        number: i32,
    ) -> Result<[u8; 32]> {
        let mut digest = Sha256::new();
        bincode::serialize_into(
            &mut digest,
            &(
                &self.root,
                &self.info.repository_uuid,
                &self.info.url,
                self.info.revision,
                number,
                entries,
            ),
        )?;
        if !entries.is_empty() {
            if let Some(destination) = Self::clean_move_destination(entries) {
                let (_, contents) = self.prepare_clean_move(entries, destination, false)?;
                digest.update(contents);
            } else {
                let (targets, sources) = self.prepare_discard(entries, false)?;
                let mut manifest = self.collect_manifest(
                    &targets,
                    String::new(),
                    StashPurpose::Automatic,
                    None,
                    sources,
                    ManifestTarget::Preview,
                )?;
                manifest.validate_paths(&self.root)?;
                manifest.created = 0;
                digest.update(serde_json::to_vec(&manifest)?);
            }
        }
        Ok(digest.finalize().into())
    }

    fn validate_stash(&mut self, entries: &[Entry]) -> Result<()> {
        if let Some(destination) = Self::clean_move_destination(entries) {
            self.prepare_clean_move(entries, destination, false)?;
        } else {
            let (targets, sources) = self.prepare_discard(entries, false)?;
            let manifest = self.collect_manifest(
                &targets,
                String::new(),
                StashPurpose::Manual,
                None,
                sources,
                ManifestTarget::Preview,
            )?;
            manifest.validate_paths(&self.root)?;
        }
        Ok(())
    }

    pub(crate) fn create_stash(
        &mut self,
        selection: &[Entry],
        message: String,
        unlock: bool,
        purpose: StashPurpose,
    ) -> Result<StashSummary> {
        if let Some(destination) = Self::clean_move_destination(selection) {
            return self.stash_clean_move(selection, destination, message, unlock, purpose);
        }
        let (mut entries, copy_sources) = self.prepare_discard(selection, unlock)?;
        let (directory, mut manifest) = self
            .save_entries(&entries, message, purpose, None, copy_sources)
            .context(BackupFailure)?;
        let summary = manifest.summary(&directory)?;
        self.verify_selection(&entries)?;
        if entries.iter().any(|entry| entry.state == State::Replaced) {
            self.capture_replacement_bases(&directory, &mut manifest, &mut entries)
                .with_context(|| format!("Stash {} saved. The replacement files remain on disk. Review their SVN scheduling.", summary.id))?;
        }
        self.discard_saved(Some(&directory), &manifest, &entries, unlock)
            .with_context(|| format!("Stash {} saved. Some changes may remain", summary.id))?;
        manifest.summary(&directory)
    }

    fn prepare_discard(
        &mut self,
        selection: &[Entry],
        unlock: bool,
    ) -> Result<(Vec<Entry>, BTreeMap<PathBuf, StashCopy>)> {
        self.check_group(selection)?;
        let mut entries = selection.to_vec();
        let copy_sources = self.expand_copies(&mut entries)?;
        for entry in &entries {
            ensure!(
                !(entry.state == State::Deleted
                    && entry.moved_to.is_some()
                    && entry.path.try_exists()?),
                "Move source was recreated. Save it separately before discarding the move."
            );
            ensure!(
                !(entry.directory && entry.partner().is_some())
                    && (entry.state != State::Replaced
                        || (!entry.directory && !entry.copied && entry.partner().is_none()))
                    && (!entry.copied
                        || entry.moved_from.is_some()
                        || relative_path(&self.root, &entry.path)?
                            .ancestors()
                            .any(|parent| copy_sources.contains_key(parent))),
                "Cannot safely restore this replacement, directory move or copy. Commit it separately."
            );
        }
        if unlock && entries.iter().any(|entry| entry.local_lock.is_some()) {
            // Validate tokens before any changes and again in unlock after the revert.
            let locks = self
                .client
                .status(&self.root, Depth::Infinity, false, true, false)?
                .into_iter()
                .filter(|entry| entry.remote_lock.is_some())
                .map(|entry| (entry.path.clone(), entry))
                .collect::<BTreeMap<_, _>>();
            self.client.check_notifications()?;
            for entry in entries
                .iter_mut()
                .filter(|entry| entry.local_lock.is_some())
            {
                let current = locks.get(&entry.path).with_context(|| {
                    format!(
                        "Lock no longer held at {}. Review locks before stashing.",
                        entry.path.display()
                    )
                })?;
                ensure!(
                    current.lock_state() == LockState::Here
                        && current.local_lock == entry.local_lock
                        && current.repository_root == entry.repository_root
                        && current.repository_path == entry.repository_path
                        && (!entry.remote_checked || entry.remote_lock == current.remote_lock),
                    "Lock changed at {}. Review locks before stashing.",
                    entry.path.display()
                );
                entry.remote_checked = true;
                entry.remote_lock = current.remote_lock.clone();
            }
        }
        Ok((entries, copy_sources))
    }

    fn capture_replacement_bases(
        &mut self,
        directory: &Path,
        manifest: &mut Manifest,
        entries: &mut [Entry],
    ) -> Result<()> {
        // Subversion hides BASE underneath a plain replacement. First persist the
        // new file and properties, then unschedule only the metadata to uncover BASE.
        for (index, entry) in entries.iter_mut().enumerate() {
            if entry.state != State::Replaced {
                continue;
            }
            let record = manifest
                .records
                .get(index)
                .context("Missing replacement record")?;
            self.verify_saved_entry(entry, record)?;
            renames::invalidate_timestamp(entry)?;
            self.client.defer_cancellation(|client| {
                let capture = (|| {
                    let path = text(&entry.path)?;
                    client.revert(std::slice::from_ref(&entry.path), Depth::Empty, true)?;
                    let record = manifest
                        .records
                        .get_mut(index)
                        .context("Missing replacement record")?;
                    record.base = Some(put(
                        directory,
                        &client.cat(path, Revision::Base, STASH_LIMIT)?,
                    )?);
                    record.original = client.properties(path, Revision::Base)?;
                    record.item.state = State::Modified;
                    record.verify(directory)?;
                    manifest.save(directory)?;
                    Manifest::load(directory, &self.root)?;
                    Ok(())
                })();
                if let Err(error) = capture {
                    let record = manifest
                        .records
                        .get(index)
                        .context("Missing replacement record")?;
                    if let Err(recovery) = recover_replacement(client, &entry.path, record) {
                        bail!(
                            "{error:#}. Unable to restore scheduling at {}. {recovery:#}",
                            entry.path.display()
                        );
                    }
                    return Err(error);
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn verify_saved_entry(&mut self, entry: &Entry, record: &Record) -> Result<()> {
        self.client.check_cancelled()?;
        let path = self.target(&entry.path)?;
        if let Some(local) = &record.local {
            ensure!(
                hash_file(&path)? == *local,
                "{} changed while saving the stash",
                path.display()
            );
        } else if matches!(record.item.state, State::Deleted | State::Missing) {
            ensure!(!path.try_exists()?, "{} was recreated", path.display());
        } else {
            ensure!(path.is_dir(), "{} changed type", path.display());
        }
        if entry.versioned && entry.state != State::Deleted {
            let expected = if entry.state == State::Missing
                || (entry.state == State::Replaced && record.item.state == State::Modified)
            {
                &record.original
            } else {
                &record.properties
            };
            ensure!(
                self.client.properties(text(&path)?, Revision::Working)? == *expected,
                "Properties changed on {}",
                path.display()
            );
        }
        Ok(())
    }

    fn discard_saved(
        &mut self,
        directory: Option<&Path>,
        manifest: &Manifest,
        entries: &[Entry],
        unlock: bool,
    ) -> Result<()> {
        let mut scheduled = Vec::new();
        let mut extra = Vec::new();
        let mut in_group = BTreeMap::new();
        let mut removed_trees = BTreeSet::new();
        for (entry, record) in entries.iter().zip(&manifest.records) {
            self.verify_saved_entry(entry, record)?;
            if entry.versioned {
                in_group.insert(entry.path.as_path(), (entry, record));
                if manifest.copy_root(&record.item.path).is_none() {
                    scheduled.push((entry, record));
                }
                if entry.directory && matches!(entry.state, State::Deleted | State::Missing) {
                    removed_trees.insert(entry.path.as_path());
                }
            }
            if matches!(record.item.state, State::Added | State::Unversioned)
                && manifest.copy_root(&record.item.path).is_none()
            {
                extra.push(record);
            }
        }
        for (root, expected) in &manifest.copy_sources {
            let path = self.target(root)?;
            ensure!(
                self.copy_source(&path)? == *expected,
                "The copy source changed. Refresh first."
            );
            let tree = self
                .client
                .status(&path, Depth::Infinity, true, false, true)?;
            self.client.check_notifications()?;
            ensure!(
                tree.len()
                    == manifest
                        .records
                        .iter()
                        .filter(|record| record.item.path.starts_with(root))
                        .count(),
                "Contents of the copied folder changed. Refresh first."
            );
            let mut expected_files = BTreeMap::new();
            for current in tree {
                let (entry, record) = in_group
                    .get(current.path.as_path())
                    .context("Copy contents changed")?;
                ensure!(
                    current.path.starts_with(&path)
                        && current.copied
                        && current.state == entry.state
                        && current.changelist == entry.changelist
                        && current.partner().is_none()
                        && !current.external
                        && !current.switched
                        && current.conflict.is_none(),
                    "Scheduling changed at {}",
                    current.path.display()
                );
                self.verify_saved_entry(entry, record)?;
                expected_files.insert(current.path, *record);
            }
            // A cancellation between unscheduling a copy and moving its files
            // would leave an unversioned obstruction at its restore path.
            self.client.defer_cancellation(|client| {
                client.revert(std::slice::from_ref(&path), Depth::Infinity, true)?;
                if !path.try_exists()? {
                    return Ok(());
                }
                let status = client.status(&path, Depth::Empty, true, false, true)?;
                client.check_notifications()?;
                ensure!(status.iter().all(|entry| !entry.versioned && !entry.external),
                    "The copy is still under SVN control at {}", path.display());
                verify_unscheduled_copy(&path, &expected_files)?;
                trash::delete(&path)?;
                Ok(())
            }).with_context(|| format!(
                "Could not finish removing the saved copy at {}. Check for unversioned files before applying the stash.",
                path.display()
            ))?;
        }
        // Reverting an added parent at depth empty requires its added children to be
        // unscheduled first. Verify each independent unit again right before reverting.
        scheduled.sort_by_key(|(entry, _)| std::cmp::Reverse(entry.path.components().count()));
        // A deleted parent can only be reverted recursively. Reverting it first
        // converts moves out of the subtree into dangling copy schedules.
        let mut detached = BTreeSet::new();
        for (entry, record) in &scheduled {
            if let Some(source) = &entry.moved_from
                && (source.ancestors().any(|path| removed_trees.contains(path))
                    || entry.path.ancestors().skip(1).any(|path| {
                        in_group
                            .get(path)
                            .is_some_and(|(parent, _)| parent.state == State::Added)
                    }))
            {
                let (original, saved) = in_group
                    .get(source.as_path())
                    .context("Missing move source")?;
                self.verify_saved_entry(original, saved)?;
                self.verify_saved_entry(entry, record)?;
                self.client
                    .revert(std::slice::from_ref(&entry.path), Depth::Empty, true)?;
                detached.insert(entry.path.clone());
            }
        }
        for (entry, record) in scheduled {
            if entry.moved_from.is_some() {
                continue;
            }
            if let Some(parent) = entry
                .path
                .ancestors()
                .filter(|path| removed_trees.contains(path))
                .last()
            {
                if parent == entry.path {
                    // SVN cannot revert individual paths below a deleted ancestor. All
                    // descendants have been backed up and the entire tree must still be absent.
                    self.verify_saved_entry(entry, record)?;
                    self.client.revert(
                        std::slice::from_ref(&entry.path),
                        Depth::Infinity,
                        false,
                    )?;
                }
                continue;
            }
            let mut group = vec![entry.path.clone()];
            if let Some(destination) = &entry.moved_to
                && !detached.contains(destination)
            {
                let (partner, saved) = in_group
                    .get(destination.as_path())
                    .context("Missing move target")?;
                self.verify_saved_entry(partner, saved)?;
                group.push(destination.clone());
            }
            self.verify_saved_entry(entry, record)?;
            self.client.revert(&group, Depth::Empty, false)?;
        }
        extra.sort_by_key(|record| std::cmp::Reverse(record.item.path.components().count()));
        for record in extra {
            self.client.check_cancelled()?;
            let path = self.target(&record.item.path)?;
            if !path.try_exists()? {
                continue;
            }
            ensure!(
                self.local_entry(&path)?
                    .is_none_or(|entry| !entry.versioned && !entry.external),
                "The path is still under SVN control at {}",
                path.display()
            );
            if record.item.directory {
                if path.read_dir()?.next().is_none() {
                    fs::remove_dir(path)?;
                }
            } else {
                let digest = record.local.as_ref().context("Missing file fingerprint")?;
                if let Some(directory) = directory {
                    record.verify(directory)?;
                }
                ensure!(hash_file(&path)? == *digest, "{} changed", path.display());
                trash::delete(path)?;
            }
        }
        if unlock {
            let locked = entries
                .iter()
                .filter(|entry| entry.local_lock.is_some())
                .cloned()
                .collect::<Vec<_>>();
            if !locked.is_empty() {
                self.unlock(&locked, UnlockMode::Here)?;
            }
        }
        Ok(())
    }

    fn verify_removed_children(
        &mut self,
        path: &Path,
        completed: &BTreeMap<String, State>,
    ) -> Result<()> {
        ensure!(path.read_dir()?.next().is_none(), "Directory is not empty");
        // An empty directory on disk can still contain missing versioned children
        // with property changes. SVN's recursive delete would erase those changes.
        let entries = self
            .client
            .status(path, Depth::Infinity, true, false, true)?;
        self.client.check_notifications()?;
        for entry in entries {
            let expected = if entry.path == path {
                Some(&State::Normal)
            } else {
                completed.get(&path_key(&entry.path))
            };
            ensure!(
                entry.versioned
                    && !entry.external
                    && !entry.switched
                    && (!entry.sparse || entry.state == State::Deleted)
                    && entry.conflict.is_none()
                    && !entry.properties.changed()
                    && expected == Some(&entry.state),
                "Cannot remove the folder. Review {} first.",
                entry.path.display()
            );
        }
        Ok(())
    }

    fn apply_record(
        &mut self,
        directory: &Path,
        record: &Record,
        completed: &BTreeMap<String, State>,
        copy: Option<(&Path, &StashCopy)>,
    ) -> Result<()> {
        let path = self.target(&record.item.path)?;
        if record.item.state == State::Replaced {
            // A forced worker stop may leave the durable local copy with no BASE yet.
            record.verify(directory)?;
            return self
                .client
                .defer_cancellation(|client| recover_replacement(client, &path, record));
        }
        let pristine = copy.is_some() && record.base.is_some() && record.base == record.local;
        let (base, stored) = if pristine {
            (None, None)
        } else {
            (
                blob(directory, record.base.as_ref(), STASH_LIMIT)?,
                blob(directory, record.local.as_ref(), STASH_LIMIT)?,
            )
        };
        let copy_root = copy.filter(|(root, _)| *root == record.item.path);
        if let Some((_, source)) = copy_root {
            if !path.try_exists()? {
                verify_absent(&path)?;
                ensure!(
                    self.local_entry(&path)?
                        .is_none_or(|entry| !entry.versioned && entry.conflict.is_none()),
                    "Destination already scheduled"
                );
                let url = repository_url(&self.info.repository_root, &source.repository_path)?;
                check_repository(&self.info.repository_root, &url)?;
                self.client.restore_copy(&url, source.revision, &path)?;
            }
            ensure!(
                self.copy_source(&path)? == *source,
                "An unrelated item occupies the copy destination"
            );
        }
        let original_state = self.local_entry(&path)?.unwrap_or_default();
        ensure!(
            !original_state.external
                && !original_state.switched
                && original_state.conflict.is_none(),
            "Unsafe status"
        );
        let exists = path.try_exists()?;
        let directory_item = record.item.directory;
        ensure!(
            !exists || path.is_dir() == directory_item,
            "Path type changed"
        );
        let current = if exists && !directory_item && !pristine {
            Some(read(&path, STASH_LIMIT)?)
        } else {
            None
        };
        let adding =
            copy.is_none() && matches!(record.item.state, State::Added | State::Unversioned);
        let deleting = matches!(record.item.state, State::Missing | State::Deleted);
        if deleting && !exists {
            ensure!(
                original_state.versioned
                    && !original_state.properties.changed()
                    && original_state.partner().is_none()
                    && record.item.state == original_state.state,
                "Delete scheduling changed"
            );
            if record.item.state == State::Missing {
                ensure!(
                    self.client.properties(text(&path)?, Revision::Working)? == record.original,
                    "Missing item has property changes"
                );
            }
            return Ok(());
        }
        if adding && original_state.versioned {
            ensure!(
                exists
                    && record.item.state == State::Added
                    && original_state.state == State::Added
                    && !original_state.copied
                    && original_state.partner().is_none(),
                "A versioned path now occupies this location"
            );
        }
        if directory_item
            && record.item.state == State::Added
            && exists
            && !original_state.versioned
        {
            ensure!(
                path.read_dir()?.next().is_none(),
                "Unversioned folder already contains files"
            );
        }
        if copy.is_some() {
            ensure!(
                exists
                    && original_state.versioned
                    && original_state.copied
                    && original_state.partner().is_none()
                    && (original_state.changelist.is_empty()
                        || original_state.changelist == record.changelist)
                    && if copy_root.is_some() {
                        original_state.state == State::Added
                    } else {
                        matches!(original_state.state, State::Normal | State::Modified)
                    },
                "Copy scheduling changed"
            );
            ensure!(
                self.client.properties(text(&path)?, Revision::Base)? == record.original
                    && (directory_item || Some(hash_base(&mut self.client, &path)?) == record.base),
                "Copy contents differ from the saved source"
            );
        } else if !adding {
            ensure!(
                original_state.versioned
                    && exists
                    && !original_state.copied
                    && original_state.partner().is_none()
                    && matches!(
                        original_state.state,
                        State::Normal | State::Modified | State::Merged
                    ),
                "Item disappeared or its scheduling changed"
            );
        } else if exists {
            ensure!(
                current == stored
                    && (!original_state.versioned
                        || (record.item.state == State::Added
                            && original_state.state == State::Added)),
                "An unrelated file already exists"
            );
        }
        let properties = if original_state.versioned {
            self.client.properties(text(&path)?, Revision::Working)?
        } else {
            Properties::new()
        };
        if deleting {
            ensure!(
                original_state.state == State::Normal
                    && current == base
                    && properties == record.original,
                "Cannot delete a changed item"
            );
            if directory_item {
                self.verify_removed_children(&path, completed)?;
            }
            if record.item.state == State::Deleted {
                self.client.delete(&[path], false, false)?;
            } else {
                trash::delete(&path)?;
            }
            return Ok(());
        }
        let merged_properties =
            merge_properties(&record.original, &properties, &record.properties)?;
        let contents = match (&base, &current, &stored) {
            (Some(base), Some(local), Some(saved)) => Some(merge_bytes(base, local, saved)?),
            (None, _, Some(saved)) if adding => Some(saved.clone()),
            (_, _, None) if directory_item || !adding => None,
            _ => bail!("Incomplete stash record"),
        };
        self.client.check_cancelled()?;
        if !exists && adding {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            if directory_item {
                fs::create_dir(&path)?;
            }
        }
        if let Some(contents) = contents
            && Some(&contents) != current.as_ref()
        {
            write_file(&path, &contents, current.as_deref())?;
        }
        let schedule =
            adding && record.item.state == State::Added && original_state.state != State::Added;
        if schedule {
            self.client.add(&path, Depth::Empty)?;
        }
        if record.item.state != State::Unversioned {
            let properties = if schedule {
                self.client.properties(text(&path)?, Revision::Working)?
            } else {
                properties
            };
            set_properties(&mut self.client, &path, &properties, &merged_properties)?;
            if !record.changelist.is_empty() {
                self.client.changelist(&[path], Some(&record.changelist))?;
            }
        }
        Ok(())
    }

    fn apply(
        &mut self,
        id: &str,
        paths: &[PathBuf],
        copy_sources: &BTreeMap<PathBuf, StashCopy>,
        remove_after: bool,
    ) -> Result<String> {
        let (directory, manifest) = self.load_stash(id)?;
        let requested = paths.iter().collect::<BTreeSet<_>>();
        let mut selected = manifest
            .records
            .iter()
            .filter(|record| paths.is_empty() || requested.contains(&record.item.path))
            .collect::<Vec<_>>();
        ensure!(
            !selected.is_empty() && (paths.is_empty() || paths.len() == selected.len()),
            "Select valid stash entries"
        );
        if !paths.is_empty() {
            let deleting = selected
                .iter()
                .filter(|record| {
                    record.item.directory
                        && matches!(record.item.state, State::Deleted | State::Missing)
                })
                .map(|record| record.item.path.as_path())
                .collect::<BTreeSet<_>>();
            if !deleting.is_empty() {
                for record in &manifest.records {
                    if !requested.contains(&record.item.path) {
                        ensure!(
                            !record
                                .item
                                .path
                                .ancestors()
                                .skip(1)
                                .any(|parent| deleting.contains(parent)),
                            "Select all children before removing a folder, including {}",
                            record.item.path.display()
                        );
                    }
                }
            }
            let folders = manifest
                .records
                .iter()
                .filter(|record| {
                    record.item.directory
                        && matches!(record.item.state, State::Added | State::Unversioned)
                })
                .map(|record| (path_key(&record.item.path), record))
                .collect::<BTreeMap<_, _>>();
            let mut included = paths
                .iter()
                .map(|path| path_key(path))
                .collect::<BTreeSet<_>>();
            for path in paths {
                for parent in path.ancestors().skip(1) {
                    let key = path_key(parent);
                    if let Some(&record) = folders.get(&key)
                        && included.insert(key)
                    {
                        // Restoring only a child must still validate its original added parent.
                        selected.push(record);
                    }
                }
            }
        }
        let reviewed = selected
            .iter()
            .map(|record| &record.item.path)
            .collect::<BTreeSet<_>>();
        let expected = manifest
            .copy_sources
            .iter()
            .filter(|(root, _)| reviewed.contains(root))
            .map(|(root, source)| (root.clone(), source.clone()))
            .collect::<BTreeMap<_, _>>();
        ensure!(
            expected == *copy_sources,
            "Copy sources changed. Review this stash again."
        );
        let mut trees = BTreeMap::<&PathBuf, BTreeMap<PathBuf, bool>>::new();
        for record in &manifest.records {
            if let Some(root) = manifest.copy_root(&record.item.path) {
                ensure!(
                    reviewed.contains(root) == reviewed.contains(&record.item.path),
                    "Select the entire copied folder {}",
                    root.display()
                );
                if reviewed.contains(root) {
                    trees
                        .entry(root)
                        .or_default()
                        .insert(record.item.path.clone(), record.item.directory);
                }
            }
        }
        self.verify_locations(selected.iter().map(|record| record.item.path.as_path()))?;
        let mut moved = BTreeSet::new();
        let mut conflicts = Vec::new();
        for record in &selected {
            self.client.check_cancelled()?;
            record.verify(&directory)?;
            if let Some(source) = &record.moved_from {
                ensure!(
                    selected.iter().any(|item| &item.item.path == source),
                    "Select both sides of a move"
                );
                moved.insert(source.clone());
                moved.insert(record.item.path.clone());
            }
        }
        ensure!(
            manifest
                .records
                .iter()
                .all(
                    |item| item.moved_from.as_ref().is_none_or(|source| !selected
                        .iter()
                        .any(|candidate| &candidate.item.path == source)
                        || selected
                            .iter()
                            .any(|record| record.item.path == item.item.path))
                ),
            "Select both sides of a move"
        );
        // A repository copy is recursive. Verify that even an imported stash
        // describes every path that will be created before changing the WC.
        for (root, mut tree) in trees {
            let source = copy_sources.get(root).context("Missing copy source")?;
            let url = repository_url(&self.info.repository_root, &source.repository_path)?;
            check_repository(&self.info.repository_root, &url)?;
            let files = self.client.list(&url, Revision::Number(source.revision))?;
            for (name, directory) in files {
                let member = root.join(name);
                ensure!(
                    tree.remove(&member) == Some(directory),
                    "Copy source includes unexpected path {}",
                    member.display()
                );
            }
            ensure!(
                tree.is_empty(),
                "Copy source no longer matches the saved tree"
            );
        }
        selected.sort_by_key(|record| {
            let depth = record.item.path.components().count();
            match record.item.state {
                State::Deleted | State::Missing => (1, usize::MAX - depth),
                _ => (0, depth),
            }
        });
        let mut blocked_directories = BTreeSet::new();
        let mut blocked_deletions = BTreeSet::new();
        let mut completed = BTreeMap::new();
        for record in &selected {
            self.client.check_cancelled()?;
            if moved.contains(&record.item.path) && record.moved_from.is_none() {
                continue;
            }
            let blocked = |path: &Path| {
                path.ancestors()
                    .skip(1)
                    .any(|parent| blocked_directories.contains(&path_key(parent)))
            };
            if blocked(&record.item.path) || record.moved_from.as_deref().is_some_and(blocked) {
                conflicts.push(format!(
                    "{} — Parent folder conflicted",
                    record.item.path.display()
                ));
                continue;
            }
            let removing = matches!(record.item.state, State::Deleted | State::Missing);
            let result = if removing && blocked_deletions.contains(&path_key(&record.item.path)) {
                Err(anyhow::anyhow!("A child of this directory conflicted"))
            } else if let Some(source) = &record.moved_from {
                let source_record = selected
                    .iter()
                    .find(|other| &other.item.path == source)
                    .context("Missing source")?;
                if let Some(digest) = manifest.move_digest {
                    self.restore_clean_move(source_record, record, digest)
                } else {
                    self.apply_move(&directory, source_record, record)
                }
            } else {
                let copy = manifest.copy_root(&record.item.path).and_then(|root| {
                    copy_sources
                        .get(root)
                        .map(|source| (root.as_path(), source))
                });
                self.apply_record(&directory, record, &completed, copy)
            };
            if let Err(error) = result {
                for path in std::iter::once(&record.item.path).chain(record.moved_from.iter()) {
                    blocked_deletions.extend(path.ancestors().skip(1).map(path_key));
                }
                if record.item.directory {
                    blocked_directories.insert(path_key(&record.item.path));
                }
                conflicts.push(format!("{} — {error:#}", record.item.path.display()));
            } else if removing {
                completed.insert(
                    path_key(&self.root.join(&record.item.path)),
                    record.item.state,
                );
            } else if let Some(source) = &record.moved_from {
                completed.insert(path_key(&self.root.join(source)), State::Deleted);
            }
        }
        if !conflicts.is_empty() {
            bail!(
                "Stash retained. Some changes were not applied.\n{}",
                conflicts.join("\n")
            );
        }
        self.client.check_cancelled()?;
        if manifest.manual
            && remove_after
            && (paths.is_empty() || paths.len() == manifest.records.len())
        {
            trash::delete(&directory)?;
        }
        Ok(format!("Applied {} stashed items", selected.len()))
    }

    fn apply_move(&mut self, directory: &Path, old: &Record, new: &Record) -> Result<()> {
        ensure!(
            !old.item.directory && !new.item.directory,
            "Directory move requires manual restoration"
        );
        let source = self.target(&old.item.path)?;
        let destination = self.target(&new.item.path)?;
        let base = blob(directory, old.base.as_ref(), STASH_LIMIT)?.context("Missing move base")?;
        let saved =
            blob(directory, new.local.as_ref(), STASH_LIMIT)?.context("Missing move target")?;
        let source_entry = self.local_entry(&source)?.context("Missing move source")?;
        let destination_entry = self.local_entry(&destination)?;
        ensure!(
            source_entry.versioned
                && source_entry.conflict.is_none()
                && !source_entry.copied
                && !source_entry.external
                && !source_entry.switched,
            "Move source changed"
        );
        if !source.try_exists()? && destination.is_file() {
            ensure!(
                source_entry.state == State::Deleted
                    && source_entry.moved_to.as_ref() == Some(&destination)
                    && destination_entry
                        .as_ref()
                        .is_some_and(|entry| entry.state == State::Added
                            && entry.versioned
                            && !entry.switched
                            && entry.conflict.is_none()
                            && !entry.external
                            && entry.moved_from.as_ref() == Some(&source)),
                "Move scheduling changed"
            );
        } else {
            ensure!(
                !destination.try_exists()? && read(&source, STASH_LIMIT)? == base,
                "Source changed or destination exists"
            );
            ensure!(
                source_entry.state == State::Normal
                    && source_entry.partner().is_none()
                    && destination_entry.is_none_or(|entry| !entry.versioned),
                "Move scheduling changed"
            );
            ensure!(
                self.client.properties(text(&source)?, Revision::Working)? == old.original,
                "Source properties changed"
            );
            self.client.rename(&source, &destination, false)?;
        }
        let current = read(&destination, STASH_LIMIT)?;
        let properties = self
            .client
            .properties(text(&destination)?, Revision::Working)?;
        let merged = merge_properties(&old.original, &properties, &new.properties)?;
        if current != saved {
            ensure!(current == base, "Move target changed");
            write_file(&destination, &saved, Some(&base))?;
        }
        set_properties(&mut self.client, &destination, &properties, &merged)?;
        if !new.changelist.is_empty() {
            self.client
                .changelist(&[destination], Some(&new.changelist))?;
        }
        Ok(())
    }

    pub fn stash_diff(
        &mut self,
        id: &str,
        path: &Path,
        working: bool,
        other: Option<&str>,
        limit: usize,
    ) -> Result<Diff> {
        let (directory, manifest) = self.load_stash(id)?;
        let record = manifest
            .records
            .iter()
            .find(|record| record.item.path == path)
            .context("Item not in stash")?;
        let mut diff = Diff {
            path: self.target(path)?,
            before_label: "Stash base".into(),
            after_label: manifest.message,
            before: blob(&directory, record.base.as_ref(), limit)?,
            after: blob(&directory, record.local.as_ref(), limit)?,
            old_properties: record.original.clone(),
            new_properties: record.properties.clone(),
            ..Diff::default()
        };
        if let Some(other_id) = other {
            let (directory, other_manifest) = self.load_stash(other_id)?;
            let other_record = other_manifest
                .records
                .iter()
                .find(|item| item.item.path == path)
                .context("Item not in second stash")?;
            diff.before = diff.after;
            diff.before_label = diff.after_label;
            diff.old_properties = diff.new_properties;
            diff.after = blob(&directory, other_record.local.as_ref(), limit)?;
            diff.after_label = other_manifest.message;
            diff.new_properties = other_record.properties.clone();
        } else if working {
            diff.before = diff.after;
            diff.before_label = diff.after_label;
            diff.old_properties = diff.new_properties;
            diff.after_label = "Working copy".into();
            diff.after = if diff.path.is_file() {
                Some(read(&diff.path, limit)?)
            } else {
                None
            };
            diff.new_properties = if self
                .local_entry(&diff.path)?
                .is_some_and(|entry| entry.versioned)
            {
                self.client
                    .properties(text(&diff.path)?, Revision::Working)?
            } else {
                Properties::new()
            };
        }
        Ok(diff)
    }

    pub fn stash_action(&mut self, action: StashAction, selection: &[Entry]) -> Result<Reply> {
        if matches!(action, StashAction::Create { .. } | StashAction::Preview) {
            let mut parents = BTreeSet::new();
            for entry in selection {
                for parent in entry.path.ancestors().skip(1) {
                    if !parent.starts_with(&self.root) || !parents.insert(parent) {
                        break;
                    }
                    self.client.check_cancelled()?;
                    ensure!(
                        self.local_entry(parent)?
                            .is_none_or(|item| item.conflict.is_none()),
                        "Resolve the conflict at {} before stashing its children",
                        parent.display()
                    );
                }
            }
        }
        let message = match action {
            StashAction::List => {
                let mut result = Vec::new();
                let mut warnings = Vec::new();
                for entry in fs::read_dir(self.stash_directory()?)? {
                    self.client.check_cancelled()?;
                    let directory = entry?.path();
                    if directory
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with('.'))
                    {
                        continue;
                    }
                    let summary = Manifest::load(&directory, &self.root).and_then(|stored| {
                        if stored.repository_uuid != self.info.repository_uuid
                            || stored.repository_url != self.info.url
                        {
                            return Ok(None);
                        }
                        stored.summary(&directory).map(Some)
                    });
                    match summary {
                        Ok(Some(stash)) => result.push(stash),
                        Ok(None) => {}
                        Err(error) => warnings.push(format!(
                            "Cannot read stash {}. {error:#}",
                            directory.display()
                        )),
                    }
                }
                result.sort_by_key(|summary| std::cmp::Reverse(summary.created_millis));
                return Ok(Reply::Stashes {
                    stashes: result,
                    warnings,
                });
            }
            StashAction::Preview => {
                self.validate_stash(selection)?;
                return Ok(Reply::StashReady);
            }
            StashAction::Create { message, unlock } => {
                let message = if message.trim().is_empty() {
                    let first = selection
                        .iter()
                        .find(|entry| !entry.directory)
                        .or_else(|| selection.first())
                        .context("No changes selected")?;
                    let name = first
                        .path
                        .file_name()
                        .unwrap_or(first.path.as_os_str())
                        .to_string_lossy();
                    if selection.len() == 1 {
                        name.into_owned()
                    } else {
                        format!("{name} + {} more", selection.len() - 1)
                    }
                } else {
                    message
                };
                let stored = self.create_stash(selection, message, unlock, StashPurpose::Manual)?;
                format!("Saved {} items in {}", stored.items.len(), stored.message)
            }
            StashAction::Apply {
                id,
                paths,
                copy_sources,
                remove_after,
            } => self.apply(&id, &paths, &copy_sources, remove_after)?,
            StashAction::Delete { id } => {
                let (directory, _) = self.load_stash(&id)?;
                trash::delete(directory)?;
                "Stash moved to Recycle Bin".into()
            }
            StashAction::Rename { id, message } => {
                let (directory, mut manifest) = self.load_stash(&id)?;
                manifest.message = message;
                manifest.save(&directory)?;
                "Renamed stash".into()
            }
            StashAction::Export { id, destination } => {
                ensure!(
                    destination.is_absolute() && !destination.try_exists()?,
                    "Choose a new export folder"
                );
                let (directory, manifest) = self.load_stash(&id)?;
                let pending =
                    tempfile::tempdir_in(destination.parent().context("Choose a folder")?)?;
                copy_blobs(&manifest, &directory, pending.path())?;
                manifest.save(pending.path())?;
                fs::rename(pending.path(), destination)?;
                drop(pending.keep());
                "Stash exported".into()
            }
            StashAction::Import { source } => {
                ensure!(
                    source.is_absolute()
                        && source.is_dir()
                        && !paths::is_link(&fs::symlink_metadata(&source)?),
                    "Choose a stash folder"
                );
                let pending = tempfile::tempdir_in(self.stash_directory()?)?;
                let manifest = if source.join("manifest").try_exists()? {
                    let manifest = Manifest::load(&source, &self.root)?;
                    ensure!(
                        manifest.repository_uuid == self.info.repository_uuid
                            && manifest.repository_url == self.info.url,
                        "Repository or branch mismatch"
                    );
                    copy_blobs(&manifest, &source, pending.path())?;
                    manifest
                } else {
                    self.import_hare(&source, pending.path())?
                };
                self.install_stash(pending, &manifest)?;
                "Imported stash".into()
            }
        };
        Ok(Reply::Completed(message))
    }

    fn import_hare(&self, source: &Path, pending: &Path) -> Result<Manifest> {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct HareStash {
            message: String,
            working_copy_root: PathBuf,
            revision: Option<i32>,
            items: Vec<HareItem>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct HareItem {
            relative_path: PathBuf,
            is_directory: bool,
            kind: State,
            content_changed: bool,
            has_base_content: bool,
            has_working_content: bool,
            base_properties: Option<BTreeMap<String, String>>,
            working_properties: Option<BTreeMap<String, String>>,
        }
        fn decode_properties(values: Option<BTreeMap<String, String>>) -> Result<Properties> {
            values
                .unwrap_or_default()
                .into_iter()
                .map(|(key, value)| Ok((key, STANDARD.decode(value)?)))
                .collect()
        }
        let stash: HareStash = serde_json::from_slice(&read(
            &target_path(source, Path::new("stash.json"))?,
            MANIFEST_LIMIT,
        )?)?;
        ensure!(
            stash.working_copy_root.is_absolute()
                && path_key(&stash.working_copy_root) == path_key(&self.root),
            "This HareSVN stash belongs to {}. Open its original working copy before importing.",
            stash.working_copy_root.display()
        );
        let mut records = Vec::new();
        for item in stash.items {
            ensure!(
                !item.relative_path.is_absolute(),
                "HareSVN stash contains an absolute path"
            );
            ensure!(
                item.is_directory
                    || item.kind != State::Modified
                    || (item.has_working_content == item.content_changed
                        && item.has_base_content == item.content_changed),
                "Invalid HareSVN content flags for {}",
                item.relative_path.display()
            );
            let path = if item.relative_path.as_os_str() == "."
                && item.is_directory
                && item.kind == State::Modified
                && !item.has_base_content
                && !item.has_working_content
            {
                PathBuf::new()
            } else {
                relative_path(&self.root, &item.relative_path)?
            };
            let import = |folder: &str| -> Result<String> {
                let file = target_path(source, &Path::new(folder).join(&path))?;
                put(pending, &read(&file, STASH_LIMIT)?)
            };
            let base = item.has_base_content.then(|| import("base")).transpose()?;
            let local = item
                .has_working_content
                .then(|| import("working"))
                .transpose()?;
            records.push(Record {
                item: StashItem {
                    path,
                    state: item.kind,
                    directory: item.is_directory,
                },
                base,
                local,
                original: decode_properties(item.base_properties)?,
                properties: decode_properties(item.working_properties)?,
                moved_from: None,
                changelist: String::new(),
            });
        }
        Ok(Manifest {
            version: 1,
            manual: false,
            move_digest: None,
            copy_sources: BTreeMap::new(),
            repository_uuid: self.info.repository_uuid.clone(),
            repository_url: self.info.url.clone(),
            message: stash.message,
            revision: stash.revision.unwrap_or(0),
            created: now_millis(),
            records,
        })
    }
}

fn verify_unscheduled_copy(root: &Path, expected: &BTreeMap<PathBuf, &Record>) -> Result<()> {
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        let record = expected
            .get(&path)
            .with_context(|| format!("Unexpected item at {}", path.display()))?;
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            !paths::is_link(&metadata) && metadata.is_dir() == record.item.directory,
            "Item changed at {}",
            path.display()
        );
        if metadata.is_dir() {
            for child in path.read_dir()? {
                pending.push(child?.path());
            }
        } else {
            ensure!(
                metadata.is_file() && Some(hash_file(&path)?) == record.local,
                "File changed at {}",
                path.display()
            );
        }
    }
    Ok(())
}

fn copy_blobs(manifest: &Manifest, source: &Path, destination: &Path) -> Result<()> {
    for record in &manifest.records {
        for digest in record.base.iter().chain(record.local.iter()) {
            copy_blob(
                &target_path(source, Path::new(digest))?,
                destination,
                digest,
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "writes over 1 GiB of temporary test data"]
    fn stream_pristine_copy_above_merge_limit() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let asset = directory.path().join("asset.bin");
        let archive = directory.path().join("stash");
        fs::create_dir(&archive)?;
        let file = fs::File::create_new(&asset)?;
        file.set_len(STASH_LIMIT as u64 + 1024 * 1024)?;
        drop(file);
        let digest = hash_file(&asset)?;
        copy_blob(&asset, &archive, &digest)?;
        let record = Record {
            item: StashItem {
                path: "asset.bin".into(),
                state: State::Added,
                directory: false,
            },
            base: Some(digest.clone()),
            local: Some(digest.clone()),
            original: Properties::new(),
            properties: Properties::new(),
            moved_from: None,
            changelist: String::new(),
        };
        record.verify(&archive)?;
        assert!(blob(&archive, Some(&digest), STASH_LIMIT).is_err());
        fs::File::options()
            .write(true)
            .open(archive.join(&digest))?
            .set_len(42)?;
        assert!(record.verify(&archive).is_err());
        Ok(())
    }

    #[test]
    fn retains_local_and_remote_changes_without_binary_overwrite() -> Result<()> {
        assert_eq!(
            merge_bytes(b"a\nb\nc\n", b"A\nb\nc\n", b"a\nb\nC\n")?,
            b"A\nb\nC\n"
        );
        assert!(merge_bytes(b"one\n", b"two\n", b"three\n").is_err());
        assert!(merge_bytes(b"\0a", b"\0b", b"\0c").is_err());
        Ok(())
    }
}

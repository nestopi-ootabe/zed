use crate::*;
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    sync::{Arc, atomic::AtomicBool},
};

pub(crate) struct WorkingCopy<'runtime> {
    pub root: PathBuf,
    pub storage: PathBuf,
    pub client: Client<'runtime>,
    pub info: Info,
}

struct CommitTargets {
    paths: Vec<PathBuf>,
    case_moves: BTreeSet<PathBuf>,
}

pub(crate) fn text(path: &Path) -> Result<&str> {
    path.to_str().context("The path must be valid Unicode")
}

pub(crate) fn url(value: &str) -> Result<url::Url> {
    let parsed = url::Url::parse(value).context("Invalid repository URL")?;
    ensure!(
        matches!(
            parsed.scheme(),
            "http" | "https" | "svn" | "svn+ssh" | "file"
        ) && parsed.password().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none()
            && (parsed.username().is_empty() || parsed.scheme() == "svn+ssh"),
        "Unsupported URL or embedded credentials"
    );
    Ok(parsed)
}

pub(crate) fn hash(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

pub(crate) fn check_repository(root: &str, target: &str) -> Result<()> {
    let expected = url(root)?;
    let actual = url(target)?;
    let base = expected.path().trim_end_matches('/');
    ensure!(
        actual.scheme() == expected.scheme()
            && actual.host() == expected.host()
            && actual.port_or_known_default() == expected.port_or_known_default()
            && actual.username() == expected.username()
            && (actual.path() == base
                || actual
                    .path()
                    .strip_prefix(base)
                    .is_some_and(|path| path.starts_with('/'))),
        "Use a URL in the current repository"
    );
    for part in actual.path().split('/') {
        let decoded = percent_encoding::percent_decode_str(part).decode_utf8()?;
        ensure!(
            !matches!(&*decoded, "." | "..") && !decoded.contains(['/', '\\', '\0']),
            "Invalid repository path"
        );
    }
    Ok(())
}

pub(crate) fn read(path: &Path, limit: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let input = fs::File::open(path)?;
    if input.metadata()?.len() > limit as u64 {
        return Err(anyhow::Error::new(FileTooLarge)).with_context(|| path.display().to_string());
    }
    let mut data = Vec::new();
    input
        .take(limit.saturating_add(1) as u64)
        .read_to_end(&mut data)?;
    ensure!(data.len() <= limit, FileTooLarge);
    Ok(data)
}

pub(crate) fn write_file(path: &Path, bytes: &[u8], expected: Option<&[u8]>) -> Result<()> {
    use std::os::windows::{fs::OpenOptionsExt as _, io::AsRawHandle as _};
    use windows::{
        Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ,
                GetFileInformationByHandle, REPLACE_FILE_FLAGS, ReplaceFileW,
            },
        },
        core::HSTRING,
    };
    let parent = path.parent().context("Missing parent")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    if let Some(expected) = expected {
        let metadata = fs::symlink_metadata(path)?;
        ensure!(
            metadata.is_file() && !paths::is_link(&metadata) && !metadata.permissions().readonly(),
            "Read-only or unsafe target {}",
            path.display()
        );
        let original = fs::File::options()
            .read(true)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_DELETE).0)
            .open(path)?;
        let mut information = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(HANDLE(original.as_raw_handle()), &mut information)? };
        ensure!(
            information.nNumberOfLinks == 1,
            "Cannot safely replace a hard-linked file at {}",
            path.display()
        );
        ensure!(
            read(path, expected.len())? == expected,
            "{} changed. Refresh before retrying.",
            path.display()
        );
        // ReplaceFile preserves the user's ACL and alternate streams. Keep the backup
        // if Windows moved the original before a failure installing its replacement.
        let mut replacement = file.into_temp_path();
        let backup = tempfile::tempdir_in(parent)?;
        let previous = backup.path().join("original");
        let result = unsafe {
            ReplaceFileW(
                &HSTRING::from(path.as_os_str()),
                &HSTRING::from(replacement.as_os_str()),
                &HSTRING::from(previous.as_os_str()),
                REPLACE_FILE_FLAGS::default(),
                None,
                None,
            )
        };
        drop(original);
        if let Err(error) = result {
            if previous.try_exists().unwrap_or(true) {
                let previous = backup.keep().join("original");
                bail!(
                    "Could not replace {}. Check the backup at {}. {error}",
                    path.display(),
                    previous.display()
                );
            }
            return Err(error.into());
        }
        replacement.disable_cleanup(true);
    } else {
        file.persist_noclobber(path)?;
    }
    Ok(())
}

pub(crate) fn verify_absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => bail!("{} reappeared. Refresh the SVN panel.", path.display()),
    }
}

pub(crate) fn stamp(entry: &mut Entry) -> Result<()> {
    entry.stamp = None;
    let metadata = match fs::symlink_metadata(&entry.path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !entry.versioned {
        entry.directory = metadata.is_dir();
    }
    if metadata.is_file() {
        entry.stamp = Some((
            metadata.len(),
            metadata
                .modified()?
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        ));
    }
    Ok(())
}

pub(crate) fn execute(
    runtime: &Runtime,
    request: Request,
    cancel: Arc<AtomicBool>,
    progress: impl Fn(Progress) + 'static,
    prompt: Option<AuthPrompt>,
) -> Result<Reply> {
    let Request {
        root,
        storage,
        selection,
        operation,
        credentials,
        config,
        identity,
    } = request;
    ensure!(
        root.is_absolute() && storage.is_absolute(),
        "SVN requires absolute paths"
    );
    // libsvn snapshots user settings at client creation. Keep the same rules through
    // revalidation and any explicit additions, even across different working copies.
    let _config_guard = ignores::config_guard(
        &storage,
        &operation,
        selection
            .iter()
            .any(|entry| entry.state == State::Unversioned),
    )?;
    let mut client = runtime.client(config.as_deref(), credentials.as_ref(), cancel, progress)?;
    client.check_cancelled()?;
    if matches!(
        operation,
        Operation::ReadGlobalIgnores | Operation::WriteGlobalIgnores { .. }
    ) {
        let path = runtime.config_path(config.as_deref())?;
        return ignores::global(&mut client, &path, operation);
    }
    if credentials.is_some() {
        ensure!(
            !matches!(
                operation,
                Operation::Checkout {
                    include_externals: true,
                    ..
                } | Operation::Update {
                    include_externals: true,
                    ..
                }
            ),
            "Save credentials separately for each repository before including externals"
        );
    }
    if let Some(prompt) = prompt {
        ensure!(
            credentials.is_none()
                && matches!(
                    operation,
                    Operation::Checkout { .. }
                        | Operation::Update {
                            revision: Revision::Head,
                            include_externals: true,
                            ..
                        }
                ),
            "Use interactive sign-in only for checkout or an update with externals, without default credentials"
        );
        client.enable_transfer_prompt(config.as_deref(), prompt)?;
    }
    if let Operation::Checkout {
        url: source,
        revision,
        include_externals,
    } = operation
    {
        url(&source)?;
        check_checkout_path(&root)?;
        let revision = client.checkout(&source, &root, revision, include_externals)?;
        return Ok(Reply::Completed(format!(
            "Checked out r{revision} to {}",
            root.display()
        )));
    }
    ensure!(
        discover(&root)?.as_ref() == Some(&root),
        "Working copy moved or replaced"
    );
    if let Operation::Cleanup(options) = &operation
        && identity.is_none()
        && credentials.is_none()
    {
        client.cleanup(&root, options)?;
        return Ok(Reply::Completed("Cleanup complete".into()));
    }
    let info = client.info(text(&root)?, Revision::Unspecified)?;
    ensure!(
        info.working_copy_root.as_ref() == Some(&root),
        "Different working copy"
    );
    url(&info.url)?;
    check_repository(&info.repository_root, &info.url)?;
    ensure!(
        credentials.is_none() || identity.is_some(),
        "Sign in to the current repository first"
    );
    if let Some((uuid, expected_url)) = identity {
        ensure!(
            info.repository_uuid == uuid && info.url == expected_url,
            "Repository changed. Refresh before retrying."
        );
    }
    let mut working = WorkingCopy {
        root,
        storage,
        client,
        info,
    };
    working.dispatch(operation, selection)
}

impl WorkingCopy<'_> {
    pub fn local_entry(&mut self, path: &Path) -> Result<Option<Entry>> {
        for ancestor in path
            .ancestors()
            .take_while(|ancestor| ancestor.starts_with(&self.root))
        {
            let entries = match self
                .client
                .status(ancestor, Depth::Empty, true, false, true)
            {
                Ok(entries) => entries,
                // SVN has no WC node for children of an unversioned directory.
                Err(error)
                    if error.to_string().starts_with("E155010 ") && ancestor != self.root =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            let Some(entry) = entries.into_iter().find(|entry| entry.path == ancestor) else {
                continue;
            };
            if ancestor == path {
                return Ok(Some(entry));
            }
            if !path.try_exists()? {
                return Ok(None);
            }
            ensure!(
                !entry.versioned
                    && !entry.external
                    && matches!(entry.state, State::Unversioned | State::Ignored),
                "Cannot determine SVN status for {}",
                path.display()
            );
            return Ok(Some(Entry {
                path: path.to_owned(),
                directory: path.is_dir(),
                state: entry.state,
                ..Entry::default()
            }));
        }
        Ok(None)
    }

    pub fn target(&self, path: &Path) -> Result<PathBuf> {
        target_path(&self.root, path)
    }

    pub fn verify_locations<'a>(
        &mut self,
        paths: impl IntoIterator<Item = &'a Path>,
    ) -> Result<()> {
        let mut checked = BTreeSet::new();
        let prefix = self
            .info
            .url
            .strip_prefix(self.info.repository_root.trim_end_matches('/'))
            .context("Unexpected repository root")?;
        let prefix =
            percent_encoding::percent_decode_str(prefix.trim_start_matches('/')).decode_utf8()?;
        for path in paths {
            let path = self.target(path)?;
            // Status can omit the switched flag on a request's top-level node and on its children.
            for ancestor in path.ancestors() {
                if ancestor == self.root || !checked.insert(ancestor.to_owned()) {
                    break;
                }
                self.client.check_cancelled()?;
                let entries = match self
                    .client
                    .status(ancestor, Depth::Empty, true, false, true)
                {
                    Ok(entries) => entries,
                    Err(error) if error.to_string().starts_with("E155010 ") => continue,
                    Err(error) => return Err(error),
                };
                for entry in entries {
                    let relative = entry.path.strip_prefix(&self.root)?;
                    let expected = Path::new(prefix.as_ref()).join(relative);
                    ensure!(
                        !entry.switched
                            && !entry.external
                            && (!entry.versioned
                                || (self.info.repository_root == entry.repository_root
                                    && expected == Path::new(&entry.repository_path))),
                        "Switched or external location at {}",
                        ancestor.display()
                    );
                }
            }
        }
        Ok(())
    }

    pub fn verify_deletions(&mut self, paths: &[PathBuf]) -> Result<()> {
        for path in paths {
            let path = self.target(path)?;
            ensure!(path != self.root, "Cannot delete the working copy");
            let entries = self
                .client
                .status(&path, Depth::Infinity, true, false, true)?;
            self.client.check_notifications()?;
            ensure!(
                entries
                    .iter()
                    .any(|entry| entry.path == path && entry.versioned),
                "No versioned item at {}",
                path.display()
            );
            for entry in entries {
                ensure!(
                    entry.versioned
                        && !entry.external
                        && !entry.switched
                        && entry.conflict.is_none()
                        && !entry.sparse
                        && !entry.changed(),
                    "Cannot safely delete {}. Move or resolve {} first.",
                    path.display(),
                    entry.path.display()
                );
                self.target(&entry.path)?;
                if !entry.directory {
                    self.verify_clean_file(&entry.path)?;
                }
            }
        }
        Ok(())
    }

    fn dispatch(&mut self, operation: Operation, mut selection: Vec<Entry>) -> Result<Reply> {
        use Operation::*;
        let root = self.root.clone();
        if let Status(options) = operation {
            let mut snapshot = self.status(options)?;
            self.describe_moves(&mut snapshot.entries)?;
            return Ok(Reply::Status(snapshot));
        }
        if let Inspect { path, remote } = operation {
            let path = self.target(&path)?;
            self.verify_locations([path.as_path()])?;
            if remote {
                let info = self.client.info(text(&path)?, Revision::Unspecified)?;
                check_repository(&self.info.repository_root, &info.url)?;
                ensure!(
                    info.repository_uuid == self.info.repository_uuid,
                    "This file belongs to a different repository"
                );
            }
            let mut entry = self
                .client
                .status(&path, Depth::Empty, true, remote, true)?
                .into_iter()
                .find(|entry| entry.path == path)
                .context("No status for the selected file")?;
            self.client.check_notifications()?;
            stamp(&mut entry)?;
            let properties =
                if entry.versioned && !matches!(entry.state, State::Deleted | State::Missing) {
                    self.client.properties(text(&path)?, Revision::Working)?
                } else {
                    Properties::new()
                };
            return Ok(Reply::Inspect { entry, properties });
        }
        if let Base { path, limit } = operation {
            let path = self.target(&path)?;
            let Some(entry) = self.local_entry(&path)? else {
                return Ok(Reply::Base(None));
            };
            if entry.directory
                || entry.conflict.is_some()
                || entry.external
                || entry.switched
                || (entry.state == State::Replaced && !entry.copied)
                || !entry.versioned
            {
                return Ok(Reply::Base(None));
            }
            if entry.state == State::Added && entry.moved_from.is_none() {
                return Ok(Reply::Base(Some(String::new())));
            }
            let source = self.target(entry.moved_from.as_ref().unwrap_or(&path))?;
            let data =
                self.client
                    .cat(text(&source)?, Revision::Base, limit.min(64 * 1024 * 1024))?;
            let result = match decode(&data) {
                Document::Text(file) => Some(file.text),
                Document::Binary => None,
            };
            return Ok(Reply::Base(result));
        }
        if let Diff { comparison, limit } = operation {
            return match self.diff(comparison, limit.min(MAX_DIFF_LIMIT)) {
                Ok(diff) => Ok(Reply::Diff(diff)),
                Err(error) if error.is::<FileTooLarge>() && limit < MAX_DIFF_LIMIT => {
                    Ok(Reply::DiffTooLarge)
                }
                Err(error) => Err(error),
            };
        }
        if let Log { path, start, limit } = operation {
            let target = self.target(path.as_deref().unwrap_or(&root))?;
            let info = self.client.info(text(&target)?, Revision::Unspecified)?;
            check_repository(&self.info.repository_root, &info.url)?;
            ensure!(
                info.repository_uuid == self.info.repository_uuid,
                "This file belongs to a different repository"
            );
            return Ok(Reply::Log {
                entries: self.client.log(&info.url, start, limit.clamp(1, 500))?,
                base_revision: info.revision,
                last_changed: info.last_changed,
            });
        }
        if let Blame(path) = operation {
            let target = self.target(&path)?;
            let info = self.client.info(text(&target)?, Revision::Unspecified)?;
            check_repository(&self.info.repository_root, &info.url)?;
            return Ok(Reply::Blame(
                self.client.blame(text(&target)?, Revision::Base)?,
            ));
        }
        let paths = selection
            .iter()
            .map(|entry| self.target(&entry.path))
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            selection
                .iter()
                .all(|entry| !entry.external && !entry.switched),
            "Open switched or external targets separately"
        );
        if matches!(operation, ExpandSelection) {
            let available = self.verify_selection(&selection)?;
            let omitted = selection
                .iter()
                .any(|entry| entry.omitted_children.is_some());
            let directories = selection
                .iter()
                .filter(|entry| {
                    entry.directory
                        && entry.state == State::Unversioned
                        && (!omitted || entry.omitted_children.is_some())
                })
                .map(|entry| entry.path.clone())
                .collect::<BTreeSet<_>>();
            ensure!(!directories.is_empty(), "Select an unversioned directory");
            selection.extend(available.into_values().filter(|entry| {
                entry.state == State::Unversioned
                    && !entry.external
                    && entry
                        .path
                        .ancestors()
                        .skip(1)
                        .any(|parent| directories.contains(parent))
            }));
            selection.sort_by(|left, right| left.path.cmp(&right.path));
            return Ok(Reply::Expanded(selection));
        }
        if !selection.is_empty() {
            self.verify_selection(&selection)?;
        }
        let message = match operation {
            LockTargets {
                paths,
                changes_only,
            } => {
                ensure!(!paths.is_empty(), "Select files or folders first");
                self.verify_locations(paths.iter().map(PathBuf::as_path))?;
                let paths = paths
                    .iter()
                    .map(|path| self.target(path))
                    .collect::<Result<BTreeSet<_>>>()?;
                let mut files = Vec::new();
                // A single non-verbose check returns all changes and locks. Intersecting
                // it with the reviewed paths also avoids a server round trip per file.
                let working_copy = BTreeSet::from([root]);
                let roots = if changes_only { &working_copy } else { &paths };
                for path in roots {
                    if path
                        .ancestors()
                        .skip(1)
                        .any(|parent| roots.contains(parent))
                    {
                        continue;
                    }
                    self.client.check_cancelled()?;
                    for mut entry in
                        self.client
                            .status(path, Depth::Infinity, !changes_only, true, false)?
                    {
                        if entry.directory
                            || !entry.path.starts_with(path)
                            || (changes_only && !paths.contains(&entry.path))
                            || ((!entry.versioned || entry.external)
                                && entry.remote_lock.is_none()
                                && entry.local_lock.is_none())
                        {
                            continue;
                        }
                        stamp(&mut entry)?;
                        files.push(entry);
                    }
                    self.client.check_notifications()?;
                }
                files.sort_by(|left, right| left.path.cmp(&right.path));
                files.dedup_by(|left, right| left.path == right.path);
                return Ok(Reply::LockTargets(files));
            }
            RenameCandidates { staging } => {
                return Ok(Reply::Candidates(
                    self.rename_candidates(&selection, staging)?,
                ));
            }
            StageExactMoves { renames } => {
                self.verify_exact_moves(&selection, &renames)?;
                self.prepare(&mut selection, &renames, false)?;
                "Scheduled matching moves".into()
            }
            Stage { renames } => {
                self.prepare(&mut selection, &renames, false)?;
                "Scheduled selected changes".into()
            }
            Commit(options) => self.commit(&mut selection, options)?,
            Unstage => {
                self.check_group(&selection)?;
                ensure!(
                    selection.iter().all(Entry::can_unstage),
                    "Only unconflicted scheduled additions, moves and deletions can be unstaged"
                );
                if selection
                    .iter()
                    .any(|entry| entry.properties.changed() || entry.state == State::Replaced)
                {
                    self.backup_scheduling(&mut selection)?;
                }
                let mut paths = paths;
                paths.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
                for entry in &mut selection {
                    if entry.recreated() {
                        renames::invalidate_timestamp(entry)?;
                    }
                }
                let replacements = selection
                    .iter()
                    .filter(|entry| entry.state == State::Replaced)
                    .map(|entry| &entry.path)
                    .collect::<BTreeSet<_>>();
                paths.retain(|path| !replacements.contains(path));
                if !paths.is_empty() {
                    self.client.revert(&paths, Depth::Empty, true)?;
                }
                "Unstaged selected paths, keeping files on disk".into()
            }
            Rename { name } => {
                let [entry] = selection.as_slice() else {
                    bail!("Select one item to rename")
                };
                ensure!(
                    entry.path != root
                        && Path::new(&name)
                            .file_name()
                            .is_some_and(|file| file == name.as_str()),
                    "Enter a file name, without folders"
                );
                let destination = self.target(&entry.path.with_file_name(&name))?;
                ensure!(destination != entry.path, "Enter a different name");
                let case_only = path_key(&destination) == path_key(&entry.path);
                if destination.try_exists()? {
                    ensure!(
                        case_only && destination.canonicalize()? == entry.path.canonicalize()?,
                        "Destination already exists"
                    );
                }
                if case_only {
                    let parent = entry.path.parent().context("Missing parent folder")?;
                    ensure!(
                        !self
                            .client
                            .status(parent, Depth::Children, true, false, true)?
                            .iter()
                            .any(|other| other.path != entry.path
                                && path_key(&other.path) == path_key(&destination)
                                && other.versioned),
                        "Destination already under SVN control"
                    );
                } else {
                    ensure!(
                        self.local_entry(&destination)?
                            .is_none_or(|item| !item.versioned),
                        "Destination already under SVN control"
                    );
                }
                if entry.versioned {
                    self.client.rename(&entry.path, &destination, false)?;
                } else {
                    use windows::{Win32::Storage::FileSystem::MoveFileW, core::HSTRING};
                    // std::fs::rename replaces a destination created after our checks.
                    unsafe {
                        MoveFileW(
                            &HSTRING::from(entry.path.as_os_str()),
                            &HSTRING::from(destination.as_os_str()),
                        )?
                    };
                }
                format!("Renamed to {name}")
            }
            Delete => {
                self.verify_deletions(&paths)?;
                self.client.delete(&paths, false, false)?;
                "Scheduled deletion".into()
            }
            Revert { unlock } => return self.discard_changes(selection, unlock, None),
            DiscardWithoutBackup {
                unlock,
                fingerprint,
            } => return self.discard_changes(selection, unlock, Some(fingerprint)),
            RevertHunk {
                path,
                expected,
                base,
                hunk,
            } => {
                let path = self.target(&path)?;
                self.verify_locations([path.as_path()])?;
                ensure!(
                    self.client.cat(text(&path)?, Revision::Base, base.len())? == base,
                    "BASE changed"
                );
                let replacement = replace_hunk(&base, &expected, hunk)?;
                write_file(&path, &replacement, Some(&expected))?;
                return Ok(Reply::Undo {
                    path,
                    expected: replacement,
                    restore: expected,
                });
            }
            UndoHunk {
                path,
                expected,
                restore,
            } => {
                let path = self.target(&path)?;
                self.verify_locations([path.as_path()])?;
                write_file(&path, &restore, Some(&expected))?;
                "Restored previous change".into()
            }
            PreviewUpdate { revision } => {
                let (entries, _) = self.check_update(revision)?;
                return Ok(Reply::UpdatePreview {
                    revision,
                    changes: entries.len(),
                    fingerprint: self.update_fingerprint(&entries, revision)?,
                });
            }
            Update {
                revision,
                include_externals,
                approved,
            } => self.update_to(revision, include_externals, approved)?,
            Lock { comment } => {
                ensure!(
                    selection
                        .iter()
                        .all(|entry| entry.versioned && !entry.directory),
                    "Select versioned files"
                );
                self.client.lock(&paths, &comment)?;
                format!("Locked {} file(s)", paths.len())
            }
            Unlock(mode) => {
                self.unlock(&selection, mode)?;
                format!("Unlocked {} file(s)", paths.len())
            }
            SetProperty {
                name,
                expected,
                value,
            } => {
                let [path] = paths.as_slice() else {
                    bail!("Select one property target")
                };
                ensure!(
                    !name.starts_with("svn:wc:") && !name.starts_with("svn:entry:"),
                    "Invalid property"
                );
                let properties = self.client.properties(text(path)?, Revision::Working)?;
                ensure!(
                    properties.get(&name) == expected.as_ref(),
                    "The property changed. Reopen the editor before saving."
                );
                self.client.set_property(path, &name, value.as_deref())?;
                "Properties updated".into()
            }
            EditFolderIgnores { expected, patterns } => {
                let [entry] = selection.as_slice() else {
                    bail!("Select a single versioned folder")
                };
                ensure!(
                    entry.versioned
                        && entry.directory
                        && entry.conflict.is_none()
                        && !matches!(entry.state, State::Missing | State::Deleted),
                    "Select an existing, versioned folder"
                );
                let name = "svn:global-ignores";
                let properties = self
                    .client
                    .properties(text(&entry.path)?, Revision::Working)?;
                ensure!(
                    properties.get(name) == expected.as_ref(),
                    "The folder's ignore patterns changed. Reopen the editor before saving."
                );
                let value = patterns
                    .map(|patterns| ignores::folder_patterns(&patterns))
                    .transpose()?;
                if let Some(value) = &value {
                    ensure!(
                        !value.is_empty(),
                        "Enter patterns or select Remove this property"
                    );
                }
                let previous = expected
                    .as_deref()
                    .map(std::str::from_utf8)
                    .transpose()?
                    .map(ignores::folder_patterns)
                    .transpose()?;
                if previous != value {
                    self.client.set_property(
                        &entry.path,
                        name,
                        value.as_deref().map(str::as_bytes),
                    )?;
                    "Updated svn:global-ignores. Commit the folder to share the change.".into()
                } else {
                    "No changes to svn:global-ignores.".into()
                }
            }
            Changelist { name } => {
                self.client.changelist(&paths, name.as_deref())?;
                "Changelist updated".into()
            }
            Ignore {
                directory,
                pattern,
                recursive,
                preview,
            } => {
                return self.ignore(&directory, &pattern, recursive, preview);
            }
            Resolve(choice) => {
                ensure!(
                    !selection.is_empty()
                        && selection.iter().all(|entry| entry.conflict.is_some()
                            && (choice == Resolution::Working || entry.can_resolve_side())),
                    "Select unresolved conflicts. Mine and Theirs require text-only conflicts."
                );
                self.backup_files(&selection, "Before conflict resolution")?;
                for path in paths {
                    self.client.resolve(&path, choice)?;
                }
                "Resolved conflicts".into()
            }
            Branch {
                source,
                destination,
                revision,
                message,
            } => {
                check_repository(&self.info.repository_root, &source)?;
                check_repository(&self.info.repository_root, &destination)?;
                ensure!(!message.trim().is_empty(), "Enter a commit message");
                let info = self.client.info(&source, revision)?;
                ensure!(
                    info.directory && info.repository_uuid == self.info.repository_uuid,
                    "Select a folder in this repository"
                );
                ensure!(
                    destination.starts_with(&format!("{}/", self.info.repository_root)),
                    "Branch must be in the current repository"
                );
                describe_commit(self.client.branch(
                    &source,
                    info.revision,
                    &destination,
                    &message,
                )?)?
            }
            PreviewMerge { source } => return Ok(Reply::Merge(self.preview_merge(&source)?)),
            Merge(plan) => return self.merge(plan),
            PreviewRestore { path, revision } => {
                return self.restore_revision(&path, revision, None);
            }
            Restore(plan) => return self.restore_revision(&plan.path, plan.revision, Some(&plan)),
            Stash(action) => return self.stash_action(action, &selection),
            Cleanup(options) => {
                self.client.cleanup(&self.root, &options)?;
                "Cleanup complete".into()
            }
            ReadGlobalIgnores
            | WriteGlobalIgnores { .. }
            | Status(_)
            | ExpandSelection
            | Inspect { .. }
            | Base { .. }
            | Diff { .. }
            | Log { .. }
            | Blame(_)
            | Checkout { .. } => bail!("Unexpected operation"),
        };
        Ok(Reply::Completed(message))
    }

    fn case_only_move(&self, entry: &Entry) -> Result<bool> {
        let Some(destination) = &entry.moved_to else {
            return Ok(false);
        };
        Ok(path_key(destination) == path_key(&entry.path)
            && entry.path != *destination
            && entry.path.try_exists()?
            && self.target(destination)?.canonicalize()?
                == self.target(&entry.path)?.canonicalize()?)
    }

    fn can_reinstate(&mut self, entry: &Entry) -> Result<bool> {
        let parent = entry.path.parent().context("Missing parent directory")?;
        Ok(entry.recreated()
            && self.local_entry(parent)?.is_some_and(|parent| {
                parent.directory
                    && parent.versioned
                    && parent.conflict.is_none()
                    && matches!(parent.state, State::Normal | State::Modified)
            }))
    }

    fn describe_moves(&mut self, entries: &mut [Entry]) -> Result<()> {
        let mut matches = BTreeMap::new();
        for entry in entries {
            if entry.directory || entry.external || entry.switched || entry.conflict.is_some() {
                continue;
            }
            let source = entry.moved_from.as_ref().unwrap_or(&entry.path);
            let destination = entry.moved_to.as_ref().unwrap_or(&entry.path);
            if source == destination && (!entry.recreated() || !self.can_reinstate(entry)?) {
                continue;
            }
            if let Some(&same) = matches.get(destination) {
                entry.content_matches_base = Some(same);
                continue;
            }
            let comparison = self.target(source).and_then(|source| {
                let destination = self.target(destination)?;
                self.same_as_base(&source, &destination)
            });
            match comparison {
                Ok(same) => {
                    matches.insert(destination.clone(), same);
                    entry.content_matches_base = Some(same);
                }
                Err(error) => {
                    self.client.check_cancelled()?;
                    log::warn!(
                        "Could not compare {} to BASE: {error:#}",
                        destination.display()
                    );
                }
            }
        }
        Ok(())
    }

    pub(crate) fn ignored_names(&mut self, parent: &Path) -> Result<Vec<String>> {
        let mut ignored = self.client.default_ignores()?;
        let root = self.root.clone();
        for ancestor in parent.ancestors().take_while(|dir| dir.starts_with(&root)) {
            if self.local_entry(ancestor)?.is_some_and(|entry| {
                entry.versioned && !entry.external && entry.state != State::Deleted
            }) {
                ignored.extend(self.client.inherited_ignores(ancestor)?);
                break;
            }
        }
        Ok(ignored)
    }

    fn unversioned(
        &mut self,
        path: &Path,
        recursive: bool,
        show_ignored: bool,
        limit: Option<usize>,
        result: &mut Vec<Entry>,
    ) -> Result<bool> {
        let start = result.len();
        let mut pending = vec![path.to_path_buf()];
        let ignored = self.ignored_names(path)?;
        let ignored = self.client.ignore_matcher(&ignored)?;
        while let Some(directory) = pending.pop() {
            self.client.check_cancelled()?;
            if directory.join(".svn").try_exists()?
                || paths::is_link(&fs::symlink_metadata(&directory)?)
            {
                continue;
            }
            for file in fs::read_dir(&directory)? {
                self.client.check_cancelled()?;
                let file = file?;
                let path = file.path();
                if file.file_name().eq_ignore_ascii_case(".svn") {
                    continue;
                }
                let matches_ignore = ignored.matches(&file.file_name())?;
                if matches_ignore && !show_ignored {
                    continue;
                }
                if limit.is_some_and(|limit| result.len() - start >= limit) {
                    return Ok(false);
                }
                let metadata = file.metadata()?;
                let directory = metadata.is_dir();
                let state = if paths::is_link(&metadata)
                    || (directory && path.join(".svn").try_exists()?)
                {
                    State::External
                } else if matches_ignore {
                    State::Ignored
                } else {
                    if directory && recursive {
                        pending.push(path.clone());
                    }
                    State::Unversioned
                };
                result.push(Entry {
                    path,
                    directory,
                    state,
                    external: state == State::External,
                    ..Entry::default()
                });
            }
        }
        Ok(true)
    }

    pub fn status(&mut self, options: StatusOptions) -> Result<Snapshot> {
        self.status_for(options, None)
    }

    fn status_for(
        &mut self,
        options: StatusOptions,
        selection: Option<&[Entry]>,
    ) -> Result<Snapshot> {
        let directory = self.target(options.directory.as_deref().unwrap_or(&self.root))?;
        let children = options.directory.is_some();
        let depth = if children && !options.recursive {
            Depth::Children
        } else {
            Depth::Infinity
        };
        let mut entries = if children
            && !options.remote
            && let Some(entry) = self.local_entry(&directory)?
            && !entry.versioned
        {
            vec![entry]
        } else {
            self.client
                .status(&directory, depth, children, options.remote, options.ignored)?
        };
        self.client.check_notifications()?;
        let incoming = entries.iter().any(|entry| entry.incoming.changed());
        if children {
            if entries
                .iter()
                .any(|entry| entry.path == directory && !entry.versioned)
            {
                entries.clear();
                self.unversioned(
                    &directory,
                    options.recursive,
                    options.ignored,
                    None,
                    &mut entries,
                )?;
            } else if options.recursive {
                let boundaries: BTreeSet<_> = entries
                    .iter()
                    .filter(|entry| entry.directory && (entry.external || entry.switched))
                    .map(|entry| entry.path.clone())
                    .collect();
                entries.retain(|entry| {
                    !entry
                        .path
                        .ancestors()
                        .skip(1)
                        .any(|parent| boundaries.contains(parent))
                });
                let pending = entries
                    .iter()
                    .filter(|entry| {
                        entry.state == State::Unversioned && !entry.external && entry.path.is_dir()
                    })
                    .map(|entry| entry.path.clone())
                    .collect::<Vec<_>>();
                for path in pending {
                    self.unversioned(&path, true, options.ignored, None, &mut entries)?;
                }
            }
            entries.retain(|entry| entry.path != directory);
        } else {
            entries.retain(|entry| {
                entry.changed()
                    || entry.local_lock.is_some()
                    || entry.remote_lock.is_some()
                    || entry.incoming.changed()
            });
            // A non-verbose status can collapse a scheduled deletion to its root.
            // Stash and commit review need the individual paths to validate the selection.
            {
                let mut removed = BTreeSet::<PathBuf>::new();
                for entry in &entries {
                    if entry.directory && matches!(entry.state, State::Missing | State::Deleted) {
                        removed.insert(entry.path.clone());
                    }
                }
                for directory in &removed {
                    if directory
                        .ancestors()
                        .skip(1)
                        .any(|parent| removed.contains(parent))
                    {
                        continue;
                    }
                    let children =
                        self.client
                            .status(directory, Depth::Infinity, true, false, false)?;
                    self.client.check_notifications()?;
                    entries.extend(children.into_iter().filter(|child| child.changed()));
                }
            }
            if options.include_unversioned_children {
                let wanted = selection.map(|selected| {
                    selected
                        .iter()
                        .filter(|item| item.state == State::Unversioned)
                        .flat_map(|item| item.path.ancestors())
                        .collect::<BTreeSet<_>>()
                });
                let directories = entries
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| {
                        entry.state == State::Unversioned
                            && wanted
                                .as_ref()
                                .is_none_or(|paths| paths.contains(entry.path.as_path()))
                            && entry.path.is_dir()
                    })
                    .map(|(index, entry)| (index, entry.path.clone()))
                    .collect::<Vec<_>>();
                for (index, path) in directories {
                    let start = entries.len();
                    // Never show a partial subtree as a complete selection. Operations
                    // re-enumerate the selected folders without the display limit.
                    const LIMIT: usize = 1_000;
                    let reason = match self.unversioned(
                        &path,
                        true,
                        false,
                        selection.is_none().then_some(LIMIT),
                        &mut entries,
                    ) {
                        Ok(true) => continue,
                        Ok(false) => OmittedChildren::Limit(LIMIT),
                        Err(error) => {
                            self.client.check_cancelled()?;
                            if selection.is_some() {
                                return Err(error)
                                    .with_context(|| format!("Cannot read {}", path.display()));
                            }
                            OmittedChildren::Unreadable(format!("{error:#}"))
                        }
                    };
                    entries.truncate(start);
                    entries
                        .get_mut(index)
                        .context("Missing unversioned parent")?
                        .omitted_children = Some(reason);
                }
            }
        }
        for entry in &mut entries {
            ensure!(
                entry.path.starts_with(&self.root),
                "Unexpected status outside this working copy"
            );
            stamp(entry)?;
            if !entry.versioned && entry.directory && entry.path.join(".svn").try_exists()? {
                entry.external = true;
                entry.state = State::External;
            }
        }
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        entries.dedup_by(|left, right| left.path == right.path);
        Ok(Snapshot {
            info: self.info.clone(),
            entries,
            checked_millis: options.remote.then(now_millis),
            incoming,
        })
    }

    pub fn verify_selection(&mut self, selection: &[Entry]) -> Result<BTreeMap<PathBuf, Entry>> {
        self.verify_locations(selection.iter().map(|entry| entry.path.as_path()))?;
        let mut all = BTreeMap::new();
        if selection.len() > 12
            || selection
                .iter()
                .any(|entry| entry.state == State::Unversioned)
        {
            all.extend(
                self.status_for(StatusOptions::default(), Some(selection))?
                    .entries
                    .into_iter()
                    .map(|entry| (entry.path.clone(), entry)),
            );
        }
        for expected in selection {
            self.client.check_cancelled()?;
            let path = self.target(&expected.path)?;
            ensure!(path == expected.path, "Invalid target");
            let entry = if let Some(entry) = all.remove(&path) {
                entry
            } else {
                // Explicit SVN targets bypass ignore rules. Only a fresh recursive status can
                // confirm an unversioned child is still eligible after an ignore edit.
                ensure!(
                    expected.state != State::Unversioned,
                    "{} is missing or now ignored. Refresh the SVN panel.",
                    path.display()
                );
                let mut entry = self.local_entry(&path)?.with_context(|| {
                    format!("Missing target {}. Refresh the SVN panel.", path.display())
                })?;
                stamp(&mut entry)?;
                entry
            };
            ensure!(
                !entry.external
                    && !entry.switched
                    && entry.versioned == expected.versioned
                    && entry.state == expected.state
                    && entry.directory == expected.directory
                    && (!entry.versioned
                        || (entry.revision == expected.revision
                            && entry.repository_path == expected.repository_path
                            && entry.changelist == expected.changelist
                            && entry.copied == expected.copied
                            && entry.copy_from == expected.copy_from
                            && entry.properties == expected.properties
                            && entry.partner() == expected.partner()
                            && entry.conflict == expected.conflict
                            && entry.local_lock == expected.local_lock))
                    && entry.stamp == expected.stamp,
                "The status of {} changed. Refresh the SVN panel.",
                path.display()
            );
        }
        Ok(all)
    }

    pub fn check_group(&mut self, selected: &[Entry]) -> Result<BTreeSet<PathBuf>> {
        ensure!(!selected.is_empty(), "Select changes first");
        // SVN reports only the root as moved. On case-insensitive volumes the old
        // paths still resolve to the new tree, including every deleted descendant.
        let mut roots = BTreeSet::new();
        for entry in selected {
            if self.case_only_move(entry)? {
                roots.insert(entry.path.as_path());
            }
        }
        let mut case_moves = BTreeSet::new();
        let paths = selected
            .iter()
            .map(|entry| &entry.path)
            .collect::<BTreeSet<_>>();
        for entry in selected {
            if entry.state == State::Deleted
                && entry.path.ancestors().any(|parent| roots.contains(parent))
            {
                case_moves.insert(entry.path.clone());
            } else if entry.state == State::Deleted && entry.stamp.is_some() {
                ensure!(
                    self.can_reinstate(entry)?,
                    "Resolve the recreated deletion at {} separately",
                    entry.path.display()
                );
            }
            if let Some(partner) = entry.partner() {
                ensure!(
                    paths.contains(partner),
                    "Select both sides of the move to {}",
                    partner.display()
                );
            }
            if entry.directory
                && matches!(
                    entry.state,
                    State::Deleted | State::Replaced | State::Missing
                )
            {
                let children =
                    self.client
                        .status(&entry.path, Depth::Infinity, true, false, true)?;
                if let Some(missing) = children.iter().find(|item| !paths.contains(&item.path)) {
                    bail!(
                        "Select every descendant of {} including {} ({:?})",
                        entry.path.display(),
                        missing.path.display(),
                        missing.state
                    );
                }
            }
        }
        Ok(case_moves)
    }

    pub fn unlock(&mut self, selected: &[Entry], mode: UnlockMode) -> Result<()> {
        ensure!(!selected.is_empty(), "Select locks first");
        let force = mode == UnlockMode::Break;
        let locked = self
            .client
            .status(&self.root, Depth::Infinity, false, true, false)?
            .into_iter()
            .map(|entry| (entry.path.clone(), entry))
            .collect::<BTreeMap<_, _>>();
        self.client.check_notifications()?;
        let mut urls = Vec::new();
        for entry in selected {
            let current = locked
                .get(&entry.path)
                .context("A selected lock disappeared. Refresh locks.")?;
            let state = current.lock_state();
            ensure!(
                entry.remote_checked
                    && current.repository_root == entry.repository_root
                    && current.repository_path == entry.repository_path
                    && current.remote_lock == entry.remote_lock
                    && current.local_lock == entry.local_lock
                    && if force {
                        matches!(state, LockState::Elsewhere | LockState::Stolen)
                    } else {
                        state == LockState::Here
                    },
                "Lock changed or not verified for {}. Refresh locks.",
                entry.path.display()
            );
            if mode == UnlockMode::Unchanged {
                ensure!(
                    current.state == State::Normal && !current.changed() && !current.directory,
                    "{} is no longer unchanged. Refresh locks.",
                    entry.path.display()
                );
                self.verify_clean_file(&entry.path)?;
            }
            let info = self
                .client
                .info(text(&entry.path)?, Revision::Unspecified)?;
            urls.push(info.url);
        }
        self.client.check_cancelled()?;
        if force {
            self.client.break_locks(&urls)
        } else {
            self.client.unlock(
                &selected
                    .iter()
                    .map(|entry| entry.path.clone())
                    .collect::<Vec<_>>(),
            )
        }
    }

    fn ignore(
        &mut self,
        path: &Path,
        pattern: &str,
        recursive: bool,
        preview: bool,
    ) -> Result<Reply> {
        ensure!(
            !pattern.is_empty() && !pattern.contains(['\n', '\r', '/', '\\']),
            "Enter a single name pattern"
        );
        let directory = self.target(path)?;
        self.verify_locations([directory.as_path()])?;
        ensure!(
            self.local_entry(&directory)?
                .is_some_and(|entry| entry.versioned
                    && entry.directory
                    && entry.conflict.is_none()
                    && matches!(entry.state, State::Normal | State::Modified | State::Added)),
            "Select a versioned folder"
        );
        if preview {
            return Ok(Reply::Preview(
                self.preview_ignore(&directory, pattern, recursive)?,
            ));
        }
        let key = if recursive {
            "svn:global-ignores"
        } else {
            "svn:ignore"
        };
        let props = self
            .client
            .properties(text(&directory)?, Revision::Working)?;
        let old = std::str::from_utf8(props.get(key).map(Vec::as_slice).unwrap_or_default())?;
        if !old.lines().any(|line| line == pattern) {
            let separator = if old.is_empty() || old.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            self.client.set_property(
                &directory,
                key,
                Some(format!("{old}{separator}{pattern}\n").as_bytes()),
            )?;
        }
        Ok(Reply::Completed(format!("Added {pattern} to {key}")))
    }

    fn prepare(
        &mut self,
        selected: &mut [Entry],
        renames: &[RenamePair],
        commit: bool,
    ) -> Result<CommitTargets> {
        let case_moves = self.check_group(selected)?;
        let mut targets = selected
            .iter()
            .map(|entry| entry.path.clone())
            .collect::<BTreeSet<_>>();
        let mut moves = BTreeSet::new();
        for entry in selected.iter() {
            ensure!(
                entry.conflict.is_none()
                    && !entry.external
                    && !entry.switched
                    && !matches!(
                        entry.state,
                        State::Obstructed
                            | State::Ignored
                            | State::Incomplete
                            | State::External
                            | State::Conflicted
                    ),
                "Resolve or exclude {}",
                entry.path.display()
            );
            ensure!(entry.changed(), "Not a change: {}", entry.path.display());
            if entry.state == State::Missing {
                verify_absent(&entry.path)?;
                if !renames.iter().any(|pair| pair.source == entry.path) {
                    let target = text(&entry.path)?;
                    ensure!(
                        !entry.properties.changed()
                            && self.client.properties(target, Revision::Working)?
                                == self.client.properties(target, Revision::Base)?,
                        "{} is missing and has property changes. Restore the file before scheduling a deletion.",
                        entry.path.display()
                    );
                }
            }
            let root = self.root.clone();
            for parent in entry
                .path
                .ancestors()
                .skip(1)
                .take_while(|parent| *parent != root && parent.starts_with(&root))
            {
                if targets.contains(parent) {
                    continue;
                }
                let state = self.local_entry(parent)?;
                if state
                    .as_ref()
                    .is_some_and(|s| s.versioned && s.state != State::Added)
                {
                    break;
                }
                ensure!(
                    !state.is_some_and(|s| s.state == State::Ignored || s.external),
                    "Ignored parent {}",
                    parent.display()
                );
                targets.insert(parent.to_owned());
            }
        }
        for pair in renames {
            ensure!(
                moves.insert(pair.source.clone()) && moves.insert(pair.destination.clone()),
                "Choose only one move per source and destination"
            );
            self.validate_rename(pair, selected)?;
        }
        if commit {
            self.check_mergeinfo(&targets)?;
        }
        let mut missing = BTreeSet::new();
        for path in &targets {
            if moves.contains(path) {
                continue;
            }
            self.client.check_cancelled()?;
            let explicit = selected.iter_mut().find(|entry| &entry.path == path);
            let state = match explicit.as_deref() {
                Some(entry) => entry.state,
                None => {
                    self.local_entry(path)?
                        .context("Missing parent directory")?
                        .state
                }
            };
            match state {
                State::Unversioned => self.client.add(path, Depth::Empty)?,
                State::Missing => {
                    verify_absent(path)?;
                    if !path
                        .ancestors()
                        .skip(1)
                        .any(|parent| missing.contains(parent))
                    {
                        missing.insert(path.clone());
                    }
                }
                State::Deleted if path.is_file() => {
                    let entry = explicit.context("Unexpected scheduled deletion")?;
                    if case_moves.contains(path) {
                        continue;
                    }
                    ensure!(
                        entry.recreated(),
                        "A new file obstructs a scheduled deletion. Refresh first."
                    );
                    let before = entry.stamp;
                    stamp(entry)?;
                    ensure!(
                        before == entry.stamp,
                        "Recreated file changed. Refresh first."
                    );
                    renames::invalidate_timestamp(entry)?;
                    self.client
                        .revert(std::slice::from_ref(path), Depth::Empty, true)?;
                    ensure!(
                        self.local_entry(path)?.is_some_and(|entry| matches!(
                            entry.state,
                            State::Normal | State::Modified
                        )),
                        "Recreated file status changed. Review {}",
                        path.display()
                    );
                }
                _ => {}
            }
        }
        for pair in renames {
            self.schedule_rename(pair, selected)?;
        }
        // Move metadata before deleting missing parents so the move keeps its history.
        for path in missing {
            self.client.check_cancelled()?;
            verify_absent(&path)?;
            // A build can recreate ignored files between status and scheduling.
            self.client.delete(&[path], false, true)?;
        }
        Ok(CommitTargets {
            paths: targets.into_iter().collect(),
            case_moves,
        })
    }

    fn check_mergeinfo(&mut self, targets: &BTreeSet<PathBuf>) -> Result<()> {
        let changes = self
            .client
            .status(&self.root, Depth::Infinity, false, false, false)?;
        self.client.check_notifications()?;
        let mut incomplete = false;
        for change in changes
            .iter()
            .filter(|entry| entry.versioned && entry.changed() && !targets.contains(&entry.path))
        {
            if change.state == State::Deleted && !change.directory {
                let mut entry = change.clone();
                self.target(&entry.path)?;
                stamp(&mut entry)?;
                // Bulk selection omits clean recreations. Confirm the bytes still
                // match BASE before exempting an unselected scheduled deletion.
                if self.can_reinstate(&entry)? && self.same_as_base(&entry.path, &entry.path)? {
                    continue;
                }
            }
            incomplete = true;
            break;
        }
        if !incomplete {
            return Ok(());
        }
        for entry in changes.iter().filter(|entry| {
            entry.versioned && entry.properties.changed() && entry.state != State::Deleted
        }) {
            let path = text(&entry.path)?;
            let base = if entry.state == State::Added {
                Properties::new()
            } else {
                self.client.properties(path, Revision::Base)?
            };
            let local = self.client.properties(path, Revision::Working)?;
            ensure!(
                base.get("svn:mergeinfo") == local.get("svn:mergeinfo"),
                "Select all versioned changes when committing merge tracking information"
            );
        }
        Ok(())
    }

    fn commit(&mut self, selected: &mut [Entry], options: CommitOptions) -> Result<String> {
        ensure!(!options.message.trim().is_empty(), "Enter a commit message");
        let CommitTargets { paths, case_moves } = self.prepare(selected, &options.renames, true)?;
        for expected in selected {
            if matches!(expected.state, State::Missing | State::Deleted)
                && !expected.recreated()
                && !case_moves.contains(&expected.path)
            {
                verify_absent(&expected.path)?;
            }
            let mut current = Entry {
                path: expected.path.clone(),
                ..Entry::default()
            };
            stamp(&mut current)?;
            ensure!(
                current.stamp == expected.stamp,
                "{} changed while preparing the commit. Review scheduled changes.",
                expected.path.display()
            );
        }
        self.client.check_cancelled()?;
        let result = self.client.commit(
            &paths,
            &options.message.replace("\r\n", "\n"),
            options.keep_locks,
        )?;
        let revision = result.revision;
        let mut message = describe_commit(result)?;
        if options.update_after
            && let Some(revision) = revision
        {
            match self.post_commit_update(revision) {
                Ok(true) => message.push_str(". Working copy updated"),
                Ok(false) => message.push_str(". Skipped automatic update for this working copy"),
                Err(error) => message.push_str(&format!(". Update failed. {error:#}")),
            }
        }
        Ok(message)
    }

    fn post_commit_update(&mut self, revision: i32) -> Result<bool> {
        let entries = self
            .client
            .status(&self.root, Depth::Infinity, true, false, false)?;
        let mut previous = false;
        let mut current = false;
        for entry in entries {
            if entry.switched
                || entry.external
                || entry.sparse
                || entry.conflict.is_some()
                || matches!(
                    entry.state,
                    State::Missing | State::Obstructed | State::Incomplete
                )
            {
                return Ok(false);
            }
            if !entry.versioned || entry.state == State::Added {
                continue;
            }
            if entry.revision == revision - 1 {
                previous = true;
            } else if entry.revision == revision {
                current = true;
            } else {
                return Ok(false);
            }
        }
        if previous && current {
            self.client
                .update(&self.root, Revision::Number(revision), false)?;
            return Ok(true);
        }
        Ok(false)
    }
}

fn describe_commit(result: CommitResult) -> Result<String> {
    let revision = result.revision.context("No changes were committed")?;
    let mut description = format!("Committed r{revision}");
    if let Some(warning) = result.warning {
        description.push_str(&format!(". {warning}"));
    }
    Ok(description)
}

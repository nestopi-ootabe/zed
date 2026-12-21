use crate::{
    operations::{WorkingCopy, read, stamp, text, url, verify_absent, write_file},
    stash::set_properties,
    *,
};
use anyhow::{Context, Result, ensure};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

fn record_merge_change<P: Ord>(changes: &mut BTreeMap<P, State>, path: P, action: State) {
    changes
        .entry(path)
        .and_modify(|previous| {
            if *previous == State::Deleted && action == State::Added {
                *previous = State::Replaced;
            } else if !matches!(action, State::Modified | State::Conflicted) {
                *previous = action;
            }
        })
        .or_insert(action);
}

fn merge_report(root: &Path, revision: i32, actual: &[Entry], events: &[Notification]) -> Reply {
    let mut affected = BTreeMap::new();
    for event in events {
        if let Some(action) = event.merge_change() {
            record_merge_change(&mut affected, event.path.as_path(), action);
        }
    }
    let paths = actual
        .iter()
        .filter(|entry| !entry.external && entry.versioned && entry.changed())
        .filter(|entry| {
            affected.contains_key(entry.path.as_path())
                || (entry.state == State::Deleted
                    && entry.path.ancestors().skip(1).any(|path| {
                        matches!(affected.get(path), Some(State::Deleted | State::Replaced))
                    }))
        })
        .map(|entry| entry.path.clone())
        .collect::<BTreeSet<_>>();
    let changed = paths.len();
    let conflicts = actual
        .iter()
        .filter(|entry| entry.conflict.is_some() && paths.contains(&entry.path))
        .map(|entry| &entry.path)
        .chain(
            events
                .iter()
                .filter(|event| event.conflict)
                .map(|event| &event.path),
        )
        .collect::<BTreeSet<_>>();
    let skipped = events
        .iter()
        .filter(|event| event.skipped())
        .map(|event| &event.path)
        .collect::<BTreeSet<_>>();
    if changed == 0 && conflicts.is_empty() && skipped.is_empty() {
        return Reply::Merged {
            message: format!("Merge r{revision} · No changes"),
            paths,
        };
    }
    let conflict_label = if conflicts.len() == 1 {
        "conflict"
    } else {
        "conflicts"
    };
    let mut message = format!(
        "Merge r{revision} · {changed} changed · {} {conflict_label} · {} skipped",
        conflicts.len(),
        skipped.len()
    );
    for (label, paths) in [("Conflict", conflicts), ("Skipped", skipped)] {
        for path in paths {
            let relative = path.strip_prefix(root).unwrap_or(path);
            let name = if relative.as_os_str().is_empty() {
                ".".to_owned()
            } else {
                relative.display().to_string()
            };
            message.push_str(&format!("\n{label} · {name}"));
        }
    }
    Reply::Merged { message, paths }
}

pub fn join_url(base: &str, relative: &str) -> Result<String> {
    let mut url = url(base)?;
    if !relative.trim_start_matches('/').is_empty() {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("Invalid URL"))?;
        segments.pop_if_empty();
        for part in relative.trim_start_matches('/').split('/') {
            ensure!(
                !matches!(part, "." | ".." | "") && !part.contains('\\'),
                "Unsafe repository path"
            );
            segments.push(part);
        }
    }
    Ok(url.into())
}

pub fn local_log_path(info: &Info, path: &str) -> Option<PathBuf> {
    let root = info.working_copy_root.as_ref()?;
    let repository = info.repository_root.trim_end_matches('/');
    let prefix = info.url.strip_prefix(repository)?;
    let prefix = percent_encoding::percent_decode_str(prefix)
        .decode_utf8()
        .ok()?;
    let suffix = Path::new(path.trim_start_matches('/'))
        .strip_prefix(prefix.trim_start_matches('/'))
        .ok()?;
    if suffix.is_absolute() {
        return None;
    }
    Some(root.join(relative_path(root, suffix).ok()?))
}

fn verify_updated_tree(
    revision: i32,
    mut expected: BTreeMap<String, bool>,
    entries: &[Entry],
) -> Result<()> {
    for entry in entries {
        if !entry.versioned && entry.conflict.is_none() && !entry.external {
            continue;
        }
        ensure!(
            entry.versioned
                && !entry.switched
                && !entry.external
                && !entry.sparse
                && !entry.changed()
                && entry.state == State::Normal
                && entry.revision == revision
                && expected.remove(&path_key(&entry.path)) == Some(entry.directory),
            "{} is not clean at r{revision} (r{}, {:?}). Review the working copy.",
            entry.path.display(),
            entry.revision,
            entry.state
        );
    }
    if let Some((path, _)) = expected.first_key_value() {
        anyhow::bail!("Missing versioned item at r{revision}: {path}");
    }
    Ok(())
}

impl WorkingCopy<'_> {
    fn file_url(&self, path: &Path) -> Result<String> {
        let relative = relative_path(&self.root, path)?;
        join_url(&self.info.url, &text(&relative)?.replace('\\', "/"))
    }

    pub fn diff(&mut self, comparison: Comparison, limit: usize) -> Result<Diff> {
        let mut diff = Diff::default();
        match comparison {
            Comparison::Working(path) => {
                let path = self.target(&path)?;
                let entry = self.local_entry(&path)?.unwrap_or_else(|| Entry {
                    path: path.clone(),
                    state: State::Unversioned,
                    directory: path.is_dir(),
                    ..Entry::default()
                });
                let source = entry.moved_from.as_ref().unwrap_or(&path);
                let destination = entry.moved_to.as_ref().unwrap_or(&path);
                self.target(source)?;
                self.target(destination)?;
                let plain_replacement = entry.state == State::Replaced && !entry.copied;
                let has_base = entry.versioned
                    && !plain_replacement
                    && (entry.state != State::Added || entry.moved_from.is_some());
                if has_base {
                    if !entry.directory {
                        diff.before =
                            Some(self.client.cat(text(source)?, Revision::Base, limit)?);
                    }
                    diff.old_properties = self.client.properties(text(source)?, Revision::Base)?;
                }
                if destination.is_file() {
                    diff.after = Some(read(destination, limit)?);
                }
                if entry.versioned && !matches!(entry.state, State::Missing | State::Deleted)
                    || entry.moved_to.is_some()
                {
                    diff.new_properties = self
                        .client
                        .properties(text(destination)?, Revision::Working)?;
                }
                diff.path = destination.clone();
                diff.before_label = if has_base { "BASE" } else { "New file" }.into();
                diff.after_label = "Working copy".into();
                if plain_replacement {
                    diff.before_label = "Replaced file".into();
                    diff.note =
                        "The previous version is hidden by the scheduled replacement.".into();
                } else if source != destination {
                    diff.note = format!("{} → {}", source.display(), destination.display());
                } else if entry.properties.changed() && !entry.text.changed() {
                    diff.note = "Only properties changed".into();
                }
                diff.editable = !entry.directory
                    && entry.conflict.is_none()
                    && entry.partner().is_none()
                    && entry.state == State::Modified;
            }
            Comparison::Historical { path, revision } => {
                ensure!(revision > 0, "Invalid revision");
                diff.path = local_log_path(&self.info, &path.path)
                    .unwrap_or_else(|| PathBuf::from(path.path.trim_start_matches('/')));
                let target = join_url(&self.info.repository_root, &path.path)?;
                let (old, number) = if path.action == 'A'
                    && let Some((source, number)) = &path.copy_from
                {
                    (join_url(&self.info.repository_root, source)?, *number)
                } else {
                    (target.clone(), revision - 1)
                };
                if path.action != 'A' || path.copy_from.is_some() {
                    let directory = if path.action == 'R' {
                        self.client.info(&old, Revision::Number(number))?.directory
                    } else {
                        path.directory
                    };
                    if !directory {
                        diff.before =
                            Some(self.client.cat(&old, Revision::Number(number), limit)?);
                    }
                    diff.old_properties = self.client.properties(&old, Revision::Number(number))?;
                }
                if path.action != 'D' {
                    if !path.directory {
                        diff.after = Some(self.client.cat(
                            &target,
                            Revision::Number(revision),
                            limit,
                        )?);
                    }
                    diff.new_properties = self
                        .client
                        .properties(&target, Revision::Number(revision))?;
                }
                diff.before_label = format!("r{number}");
                diff.after_label = format!("r{revision}");
            }
            Comparison::Revisions {
                path,
                directory,
                from,
                to,
            } => {
                ensure!(from >= 0 && to.is_none_or(|to| to >= 0), "Invalid revision");
                let path = self.target(&path)?;
                self.verify_locations([path.as_path()])?;
                let url = self.file_url(&path)?;
                if !directory {
                    diff.before = Some(self.client.cat(&url, Revision::Number(from), limit)?);
                } else {
                    diff.note = "Folder properties only".into();
                }
                diff.old_properties = self.client.properties(&url, Revision::Number(from))?;
                diff.before_label = format!("r{from}");
                if let Some(number) = to {
                    if !directory {
                        diff.after =
                            Some(self.client.cat(&url, Revision::Number(number), limit)?);
                    }
                    diff.new_properties = self.client.properties(&url, Revision::Number(number))?;
                    diff.after_label = format!("r{number}");
                } else {
                    if path.try_exists()? {
                        if !directory && path.is_file() {
                            diff.after = Some(read(&path, limit)?);
                        }
                        if directory != path.is_dir() {
                            diff.note = "File and folder types differ".into();
                        }
                        if self.local_entry(&path)?.is_some_and(|entry| {
                            entry.versioned
                                && !matches!(entry.state, State::Deleted | State::Missing)
                        }) {
                            diff.new_properties =
                                self.client.properties(text(&path)?, Revision::Working)?;
                        }
                    } else {
                        diff.note = "Path is absent from the working copy".into();
                    }
                    diff.after_label = "Working copy".into();
                }
                diff.path = path;
            }
            Comparison::Stash {
                id,
                path,
                working,
                other_id,
            } => return self.stash_diff(&id, &path, working, other_id.as_deref(), limit),
        }
        Ok(diff)
    }

    fn merge_state(&mut self, reviewing: bool) -> Result<(Vec<u8>, Vec<PathBuf>)> {
        let mut entries = self
            .client
            .status(&self.root, Depth::Infinity, true, false, true)?;
        self.client.check_notifications()?;
        let mut obstructions = Vec::new();
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        for entry in &mut entries {
            if entry.external || !entry.versioned {
                obstructions.push(entry.path.clone());
            } else {
                ensure!(
                    !entry.switched
                        && !entry.changed()
                        && !entry.sparse
                        && entry.revision == self.info.revision,
                    "{}",
                    if reviewing {
                        "Working copy changed. Update or stash outstanding changes, then preview the merge again."
                    } else {
                        "Update and commit or stash outstanding versioned changes before merging"
                    }
                );
            }
            stamp(entry)?;
        }
        let mut digest = Sha256::new();
        digest.update(self.info.url.as_bytes());
        bincode::serialize_into(&mut digest, &entries)?;
        Ok((digest.finalize().to_vec(), obstructions))
    }

    pub fn preview_merge(&mut self, source: &str) -> Result<MergePlan> {
        crate::operations::check_repository(&self.info.repository_root, source)?;
        let (fingerprint, obstructions) = self.merge_state(false)?;
        let info = self.client.info(source, Revision::Head)?;
        ensure!(
            info.repository_uuid == self.info.repository_uuid
                && info.url != self.info.url
                && info.directory,
            "Choose another branch in this repository"
        );
        let preview = self
            .client
            .merge(&info.url, info.revision, &self.root, true)?;
        let mut changes = BTreeMap::new();
        let mut conflicts = BTreeSet::new();
        for event in preview {
            let Some(action) = event.merge_change() else {
                continue;
            };
            let path = self.target(&event.path)?;
            ensure!(
                !obstructions
                    .iter()
                    .any(|existing| path.starts_with(existing)
                        || (matches!(action, State::Deleted | State::Replaced)
                            && existing.starts_with(&path))),
                "Merge would affect unversioned or external content at {}",
                path.display()
            );
            if event.conflict {
                conflicts.insert(path.clone());
            }
            record_merge_change(&mut changes, path, action);
        }
        ensure!(
            fingerprint == self.merge_state(true)?.0,
            "Working copy changed during merge preview. Preview the merge again."
        );
        Ok(MergePlan {
            source: info.url,
            revision: info.revision,
            destination: self.info.url.clone(),
            destination_revision: self.info.revision,
            fingerprint,
            changes,
            conflicts,
        })
    }

    pub fn merge(&mut self, plan: MergePlan) -> Result<Reply> {
        crate::operations::check_repository(&self.info.repository_root, &plan.source)?;
        let info = self
            .client
            .info(&plan.source, Revision::Number(plan.revision))?;
        ensure!(
            info.repository_uuid == self.info.repository_uuid
                && info.url != self.info.url
                && info.directory,
            "Invalid merge source"
        );
        ensure!(
            plan.destination == self.info.url
                && plan.destination_revision == self.info.revision
                && plan.fingerprint == self.merge_state(true)?.0,
            "Working copy changed. Preview the merge again."
        );
        for path in plan.changes.keys() {
            let path = self.target(path)?;
            if path.is_file() {
                self.verify_clean_file(&path)?;
            }
        }
        let events = self
            .client
            .merge(&info.url, plan.revision, &self.root, false)?;
        let actual = self
            .status(StatusOptions {
                include_unversioned_children: false,
                ..Default::default()
            })
            .context("Merge finished. Could not check local changes.")?
            .entries;
        Ok(merge_report(&self.root, plan.revision, &actual, &events))
    }

    pub fn check_update(&mut self, number: i32) -> Result<(Vec<Entry>, BTreeMap<String, bool>)> {
        ensure!(number >= 0, "Choose a non-negative revision");
        let mut remote = BTreeMap::new();
        for (name, directory) in self.client.list(&self.info.url, Revision::Number(number))? {
            let path = self.target(Path::new(&name))?;
            ensure!(
                remote.insert(path_key(&path), directory).is_none(),
                "Ambiguous repository path on Windows at {}",
                path.display()
            );
        }
        let all = self
            .client
            .status(&self.root, Depth::Infinity, true, false, true)?;
        ensure!(
            all.iter().all(|entry| entry.conflict.is_none()
                && !entry.switched
                && !entry.external
                && !entry.sparse
                && !matches!(entry.state, State::Incomplete | State::Obstructed)),
            "Resolve conflicts and use a complete, unswitched working copy"
        );
        for entry in &all {
            if !entry.versioned {
                ensure!(
                    !remote.contains_key(&path_key(&entry.path))
                        && !entry
                            .path
                            .ancestors()
                            .skip(1)
                            .take_while(|parent| parent.starts_with(&self.root))
                            .any(|parent| remote.get(&path_key(parent)) == Some(&false)),
                    "Unversioned obstruction at {}",
                    entry.path.display()
                );
            } else if !entry.directory && !entry.changed() {
                self.verify_clean_file(&entry.path)?;
            }
        }
        let entries = self
            .status(StatusOptions {
                include_unversioned_children: false,
                ..Default::default()
            })?
            .entries
            .into_iter()
            .filter(|entry| entry.versioned && entry.changed() && !entry.external)
            .collect::<Vec<_>>();
        Ok((entries, remote))
    }

    pub fn update_to(
        &mut self,
        revision: Revision,
        include_externals: bool,
        approved: Option<[u8; 32]>,
    ) -> Result<String> {
        let mut backup = String::new();
        let mut remote = BTreeMap::new();
        if let Revision::Number(number) = revision {
            ensure!(
                !include_externals,
                "Choose HEAD or clear Include externals."
            );
            let (entries, expected) = self.check_update(number)?;
            ensure!(
                approved == Some(self.update_fingerprint(&entries, number)?),
                "Working copy changed. Review the update to r{number} again."
            );
            remote = expected;
            if !entries.is_empty() {
                let summary = self.create_stash(
                    &entries,
                    format!("Before update to r{number}"),
                    false,
                    crate::stash::StashPurpose::Automatic,
                )?;
                backup = format!(". Saved changes in {}", summary.id);
            }
        }
        let result = self
            .client
            .update(&self.root, revision, include_externals)
            .with_context(|| format!("Update did not complete{backup}"))?;
        let conflicts = self
            .client
            .take_notifications()
            .iter()
            .filter(|event| event.conflict)
            .count();
        if let Revision::Number(number) = revision {
            ensure!(
                result == number && conflicts == 0,
                "Requested r{number}, but SVN reported r{result} and {conflicts} conflict(s){backup}"
            );
            let verify = || -> Result<()> {
                let entries = self
                    .client
                    .status(&self.root, Depth::Infinity, true, false, true)?;
                self.client.check_notifications()?;
                verify_updated_tree(number, remote, &entries)
            };
            verify()
                .with_context(|| format!("Could not verify the update to r{number}{backup}"))?;
        }
        Ok(format!(
            "Updated to r{result}. {conflicts} conflict(s){backup}"
        ))
    }

    fn verify_restore_history(&mut self, entry: &Entry, revision: i32) -> Result<()> {
        if entry.revision == revision {
            return Ok(());
        }
        // A URL can be reused after deletion. Trace the newer node back to the
        // older revision, including for children of a directory restore.
        let newer = entry.revision.max(revision);
        let older = entry.revision.min(revision);
        let path = &entry.path;
        let local = self.client.info(text(path)?, Revision::Unspecified)?;
        let previous = self.client.info_at(
            &local.url,
            Revision::Number(newer),
            Revision::Number(older),
        ).with_context(|| format!(
            "Could not verify the history of {} between r{older} and r{newer}. It may have been deleted and recreated.",
            path.display()
        ))?;
        ensure!(
            previous.repository_uuid == self.info.repository_uuid
                && previous.url == local.url
                && previous.directory == entry.directory,
            "{} has a different history at r{revision}. Review the log before restoring.",
            path.display()
        );
        Ok(())
    }

    pub fn restore_revision(
        &mut self,
        requested: &Path,
        revision: i32,
        approved: Option<&RestorePlan>,
    ) -> Result<Reply> {
        ensure!(revision >= 1, "Invalid revision");
        let path = self.target(requested)?;
        self.verify_locations([path.as_path()])?;
        let url = self.file_url(&path)?;
        let selected_revision = Revision::Number(revision);
        let entries = self
            .client
            .status(&path, Depth::Infinity, true, false, true)?;
        let mut local = BTreeMap::new();
        let mut original = BTreeMap::new();
        for mut entry in entries {
            // An explicit status target may produce a placeholder for a file
            // that was deleted in a committed revision.
            if entry.path == path
                && !entry.versioned
                && entry.conflict.is_none()
                && !entry.switched
                && !entry.external
                && matches!(
                    entry.state,
                    State::None | State::Unversioned | State::Ignored
                )
            {
                verify_absent(&entry.path)?;
                continue;
            }
            ensure!(
                !entry.external
                    && !entry.switched
                    && entry.conflict.is_none()
                    && !entry.sparse
                    && entry.versioned
                    && matches!(entry.state, State::Normal | State::Modified),
                "Stash or resolve non-standard items before restoring {}",
                entry.path.display()
            );
            self.target(&entry.path)?;
            stamp(&mut entry)?;
            let digest = if entry.directory {
                None
            } else {
                Some(crate::operations::hash(&read(
                    &entry.path,
                    512 * 1024 * 1024,
                )?))
            };
            let properties = self
                .client
                .properties(text(&entry.path)?, Revision::Working)?;
            original.insert(entry.path.clone(), (digest, properties));
            local.insert(entry.path.clone(), entry);
        }
        let copy_parent = if local.contains_key(&path) {
            None
        } else {
            verify_absent(&path)?;
            let parent = path.parent().context("Missing parent directory")?;
            let parent = self
                .local_entry(parent)?
                .filter(|entry| {
                    entry.versioned
                        && entry.directory
                        && !entry.copied
                        && !entry.switched
                        && !entry.external
                        && entry.conflict.is_none()
                        && !entry.sparse
                        && matches!(entry.state, State::Normal | State::Modified)
                })
                .with_context(|| {
                    format!("Restore the parent folder first: {}", parent.display())
                })?;
            self.verify_restore_history(&parent, revision)?;
            Some(parent)
        };
        let target = self.client.list(&url, selected_revision)?;
        ensure!(
            target.iter().any(|(name, _)| name.is_empty()),
            "Item does not exist at r{revision}"
        );
        let pending = tempfile::tempdir()?;
        let mut restore = BTreeMap::new();
        let mut additions = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let mut remote = BTreeMap::new();
        for (index, (name, directory)) in target.into_iter().enumerate() {
            let file = if name.is_empty() {
                path.clone()
            } else {
                self.target(&path.join(&name))?
            };
            ensure!(
                file.starts_with(&path) && seen.insert(path_key(&file)),
                "Invalid or ambiguous remote path"
            );
            if let Some(entry) = local.get(&file) {
                ensure!(
                    entry.directory == directory,
                    "Item type changed at {}",
                    file.display()
                );
                self.verify_restore_history(entry, revision)?;
            } else {
                verify_absent(&file)?;
                // The copy source is pinned to an immutable revision. It can
                // contain large assets that never need to pass through memory.
                additions.insert(file, directory);
                continue;
            }
            let source = self.file_url(&file)?;
            let properties = self.client.properties(&source, selected_revision)?;
            let data = pending.path().join(index.to_string());
            let digest = if !directory {
                let bytes = self
                    .client
                    .cat(&source, selected_revision, 512 * 1024 * 1024)?;
                let digest = crate::operations::hash(&bytes);
                if approved.is_some() {
                    fs::write(&data, bytes)?;
                }
                Some(digest)
            } else {
                None
            };
            remote.insert(file.clone(), (digest, properties.clone()));
            restore.insert(file, (directory, data, properties));
        }
        ensure!(
            restore.contains_key(&path) || additions.contains_key(&path),
            "No such item"
        );
        let mut hasher = Sha256::new();
        bincode::serialize_into(
            &mut hasher,
            &(
                &self.info.repository_uuid,
                &url,
                revision,
                &copy_parent,
                &local,
                &original,
                &remote,
                &additions,
            ),
        )?;
        let fingerprint = hasher.finalize().to_vec();
        if let Some(plan) = approved {
            ensure!(
                fingerprint == plan.fingerprint,
                "The working copy changed. Preview the restore again."
            );
        } else {
            let additions = additions.into_keys().collect();
            let removals = local
                .keys()
                .filter(|file| !remote.contains_key(*file))
                .cloned()
                .collect();
            let changes = remote
                .iter()
                .filter_map(|(file, desired)| {
                    original
                        .get(file)
                        .filter(|old| *old != desired)
                        .map(|_| file.clone())
                })
                .collect();
            return Ok(Reply::Restore(RestorePlan {
                path,
                revision,
                fingerprint,
                additions,
                removals,
                changes,
            }));
        }
        let changed = local
            .values()
            .filter(|entry| entry.changed())
            .cloned()
            .collect::<Vec<_>>();
        let removed = local
            .keys()
            .filter(|item| {
                !restore.contains_key(*item)
                    && item.parent().is_none_or(|parent| {
                        !local.contains_key(parent) || restore.contains_key(parent)
                    })
            })
            .cloned()
            .collect::<Vec<_>>();
        for (file, entry) in &local {
            if !restore.contains_key(file) {
                ensure!(
                    !entry.changed(),
                    "Stash changes to {} before restoring a revision that removes it",
                    file.display()
                );
            } else if !entry.directory && original.get(file) != remote.get(file) {
                if !entry.changed() {
                    self.verify_clean_file(file)?;
                }
                ensure!(
                    !fs::metadata(file)?.permissions().readonly(),
                    "Read-only file at {}",
                    file.display()
                );
            }
        }
        self.verify_deletions(&removed)?;
        self.backup_files(&changed, &format!("Before restore to r{revision}"))?;
        self.verify_selection(
            &local
                .values()
                .chain(copy_parent.iter())
                .cloned()
                .collect::<Vec<_>>(),
        )?;
        for file in additions.keys() {
            // One copy at each missing subtree root preserves the ancestry
            // and properties of its children.
            if file
                .parent()
                .is_some_and(|parent| additions.contains_key(parent))
            {
                continue;
            }
            self.client.check_cancelled()?;
            self.target(file)?;
            verify_absent(file)?;
            self.client
                .restore_copy(&self.file_url(file)?, revision, file)?;
        }
        for (file, (directory, data, properties)) in &restore {
            self.client.check_cancelled()?;
            self.target(file)?;
            if let Some((_, properties)) = original.get(file) {
                ensure!(
                    &self.client.properties(text(file)?, Revision::Working)? == properties,
                    "Properties changed at {}",
                    file.display()
                );
            }
            if !directory {
                let expected = read(file, 512 * 1024 * 1024)?;
                ensure!(
                    original.get(file).and_then(|(digest, _)| digest.as_ref())
                        == Some(&crate::operations::hash(&expected)),
                    "File changed at {}",
                    file.display()
                );
                let bytes = fs::read(data)?;
                if expected != bytes {
                    write_file(file, &bytes, Some(&expected))?;
                }
            }
            let current = self.client.properties(text(file)?, Revision::Working)?;
            if let Some((_, expected)) = original.get(file) {
                ensure!(
                    &current == expected,
                    "Properties changed at {}",
                    file.display()
                );
            }
            set_properties(&mut self.client, file, &current, properties)?;
        }
        if !removed.is_empty() {
            self.verify_deletions(&removed)?;
            self.client.delete(&removed, false, false)?;
        }
        Ok(Reply::Completed(format!(
            "Restored r{revision} locally. Review before committing."
        )))
    }
}

#[cfg(test)]
#[test]
fn numbered_updates_require_the_complete_clean_tree() -> Result<()> {
    let entry = Entry {
        path: PathBuf::from("item"),
        revision: 42,
        state: State::Normal,
        versioned: true,
        ..Default::default()
    };
    let check = |entries: &[Entry]| {
        verify_updated_tree(
            42,
            BTreeMap::from([(path_key(&entry.path), false)]),
            entries,
        )
    };
    check(std::slice::from_ref(&entry))?;
    assert!(check(&[]).is_err());
    for invalid in [
        Entry {
            revision: 41,
            ..entry.clone()
        },
        Entry {
            properties: State::Modified,
            ..entry.clone()
        },
        Entry {
            conflict: Some(ConflictKind::Unknown),
            ..entry.clone()
        },
        Entry {
            state: State::Modified,
            ..entry.clone()
        },
        Entry {
            directory: true,
            ..entry.clone()
        },
        Entry {
            switched: true,
            ..entry.clone()
        },
    ] {
        assert!(check(&[invalid]).is_err());
    }
    let local = Entry {
        path: PathBuf::from("local"),
        state: State::Unversioned,
        ..Default::default()
    };
    check(&[entry.clone(), local])?;
    assert!(
        check(&[
            entry.clone(),
            Entry {
                path: PathBuf::from("extra"),
                ..entry.clone()
            }
        ])
        .is_err()
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn merge_report_matches_notifications_to_actual_edits() -> Result<()> {
    let root = Path::new(r"C:\wc");
    let event = |name: &str, action, conflict| Notification {
        path: root.join(name),
        action,
        conflict,
        changed: false,
        error: None,
    };
    let change = |name: &str, state| Entry {
        path: root.join(name),
        versioned: true,
        state,
        conflict: (state == State::Conflicted).then_some(ConflictKind::Text),
        ..Default::default()
    };
    let edits = [
        change("folder", State::Replaced),
        change("folder/old", State::Deleted),
        change("conflict", State::Conflicted),
        change("unrelated", State::Modified),
    ];
    let events = [
        event("folder", 8, false),
        event("folder", 9, false),
        event("folder", 49, false),
        event("conflict", 10, true),
        event("conflict", 39, true),
        event("skipped", 7, false),
        event("skipped", 68, false),
        event("unrelated", 10, false),
        event("no-change", 49, false),
    ];
    let Reply::Merged { message, paths } = merge_report(root, 123, &edits, &events) else {
        anyhow::bail!("Missing merge result")
    };
    assert_eq!(
        paths,
        BTreeSet::from([
            root.join("folder"),
            root.join("folder/old"),
            root.join("conflict")
        ])
    );
    assert_eq!(
        message,
        "Merge r123 · 3 changed · 1 conflict · 1 skipped\nConflict · conflict\nSkipped · skipped"
    );
    assert!(matches!(
        merge_report(root, 124, &edits, &[event("unrelated", 10, false)]),
        Reply::Merged { message, paths } if paths.is_empty() && message == "Merge r124 · No changes"
    ));
    Ok(())
}

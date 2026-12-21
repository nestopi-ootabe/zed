use crate::{
    operations::{WorkingCopy, stamp, text},
    *,
};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, io::Read};

const PREVIEW_LIMIT: usize = 128 * 1024;
const MAX_COMPARISONS: usize = 4096;
const MAX_PREVIEWS: usize = 128;
const MAX_PREVIEW_LINES: usize = 4096;
const MIN_SIMILARITY: u8 = 65;
const RECOMMENDATION_MARGIN: u8 = 10;

struct Candidate<'a> {
    path: &'a Path,
    digest: [u8; 32],
    lines: BTreeMap<String, usize>,
}

impl Candidate<'_> {
    fn pair(&self, other: &Self, similarity: u8) -> RenamePair {
        RenamePair {
            source: self.path.to_owned(),
            destination: other.path.to_owned(),
            source_hash: self.digest,
            destination_hash: other.digest,
            similarity,
            recommended: false,
            source_properties: [0; 32],
            destination_properties: [0; 32],
        }
    }

    fn similarity(&self, other: &Self) -> u8 {
        let shared: usize = self
            .lines
            .iter()
            .map(|(line, count)| *count.min(other.lines.get(line).unwrap_or(&0)))
            .sum();
        let total: usize = self.lines.values().chain(other.lines.values()).sum();
        (200 * shared).checked_div(total).unwrap_or_default() as u8
    }
}

fn properties_hash(properties: &Properties) -> Result<[u8; 32]> {
    let mut digest = Sha256::new();
    bincode::serialize_into(&mut digest, properties)?;
    Ok(digest.finalize().into())
}

struct MoveProperties {
    source: Properties,
    destination: Option<Properties>,
    merged: Properties,
}

fn restore_properties(client: &mut Client<'_>, path: &Path, properties: &Properties) -> Result<()> {
    let current = client.properties(text(path)?, Revision::Working)?;
    if current != *properties {
        stash::set_properties(client, path, &current, properties)?;
        ensure!(
            client.properties(text(path)?, Revision::Working)? == *properties,
            "Could not preserve properties at {}",
            path.display()
        );
    }
    Ok(())
}

fn deleted(client: &mut Client<'_>, path: &Path) -> Result<bool> {
    let entries = client.status(path, Depth::Empty, true, false, true)?;
    client.check_notifications()?;
    Ok(entries
        .iter()
        .any(|entry| entry.path == path && entry.state == State::Deleted))
}

pub(crate) fn invalidate_timestamp(entry: &mut Entry) -> Result<()> {
    // SVN may reuse a cached status if the file has BASE's size and timestamp.
    let file = fs::File::options().write(true).open(&entry.path)?;
    let previous = file.metadata()?.modified()?;
    let now = std::time::SystemTime::now();
    let margin = std::time::Duration::from_secs(2);
    let timestamp = if now.duration_since(previous).is_ok_and(|age| age >= margin) {
        now
    } else {
        previous.checked_sub(margin).unwrap_or(now)
    };
    file.set_modified(timestamp)?;
    drop(file);
    stamp(entry)
}

impl WorkingCopy<'_> {
    pub(crate) fn verified_digest(&mut self, base: &Path, file: &Path) -> Result<[u8; 32]> {
        let digest = self.read_candidate(file, false, false)?.digest;
        ensure!(
            digest == self.read_candidate(base, true, false)?.digest,
            "{} differs from BASE despite its cached status. Save a copy and refresh before continuing.",
            file.display()
        );
        Ok(digest)
    }

    pub(crate) fn same_as_base(&mut self, base: &Path, file: &Path) -> Result<bool> {
        let expected = self.read_candidate(base, true, false)?.digest;
        Ok(expected == self.read_candidate(file, false, false)?.digest)
    }

    pub(crate) fn verify_clean_file(&mut self, file: &Path) -> Result<()> {
        self.target(file)?;
        // A program can preserve both file size and mtime while changing the bytes.
        self.verified_digest(file, file)?;
        Ok(())
    }

    fn read_candidate<'a>(
        &mut self,
        path: &'a Path,
        source: bool,
        preview: bool,
    ) -> Result<Candidate<'a>> {
        let mut digest = Sha256::new();
        let mut contents = preview.then(Vec::new);
        let mut consume = |chunk: &[u8]| {
            digest.update(chunk);
            if let Some(data) = &mut contents {
                if chunk.len() <= PREVIEW_LIMIT.saturating_sub(data.len()) {
                    data.extend_from_slice(chunk);
                } else {
                    contents = None;
                }
            }
            true
        };
        if source {
            self.client
                .cat_chunks(text(path)?, Revision::Base, consume)?;
        } else {
            let mut file = fs::File::open(path)?;
            let mut buffer = [0; 32 * 1024];
            loop {
                self.client.check_cancelled()?;
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                consume(buffer.get(..count).context("Invalid read size")?);
            }
        }
        let mut lines = BTreeMap::new();
        if let Some(contents) = contents
            && let Document::Text(text) = decode(&contents)
        {
            let normalized = normalize_endings(&text.text);
            for line in normalized
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
            {
                *lines.entry(line.to_owned()).or_default() += 1;
                if lines.len() > MAX_PREVIEW_LINES {
                    lines.clear();
                    break;
                }
            }
        }
        Ok(Candidate {
            path,
            digest: digest.finalize().into(),
            lines,
        })
    }

    pub(crate) fn verify_exact_moves(
        &mut self,
        selected: &[Entry],
        pairs: &[RenamePair],
    ) -> Result<()> {
        let endpoints = pairs
            .iter()
            .flat_map(|pair| [&pair.source, &pair.destination])
            .collect::<std::collections::BTreeSet<_>>();
        let digests = pairs
            .iter()
            .map(|pair| pair.source_hash)
            .collect::<std::collections::BTreeSet<_>>();
        ensure!(
            !pairs.is_empty()
                && pairs.iter().all(|pair| pair.exact() && pair.recommended)
                && digests.len() == pairs.len()
                && endpoints.len() == 2 * pairs.len()
                && selected.len() == endpoints.len()
                && selected.iter().all(|entry| endpoints.contains(&entry.path)),
            "Review the selected moves before scheduling them"
        );
        // Another client can create an equally good match after the first scan.
        for entry in self.status(StatusOptions::default())?.entries {
            ensure!(
                entry.omitted_children.is_none(),
                "Some files are hidden. Refresh and review the moves."
            );
            let source = entry.is_move_source();
            if (!source && !entry.is_move_destination()) || endpoints.contains(&entry.path) {
                continue;
            }
            self.client.check_cancelled()?;
            let candidate = self.read_candidate(&entry.path, source, false)?;
            ensure!(
                !digests.contains(&candidate.digest),
                "Another matching file was found. Refresh and review the moves."
            );
        }
        Ok(())
    }

    pub(crate) fn rename_candidates(
        &mut self,
        selected: &[Entry],
        staging: bool,
    ) -> Result<Vec<RenamePair>> {
        let sources = selected
            .iter()
            .filter(|entry| entry.is_move_source())
            .collect::<Vec<_>>();
        let targets = selected
            .iter()
            .filter(|entry| entry.is_move_destination())
            .collect::<Vec<_>>();
        if sources.is_empty() || targets.is_empty() {
            return Ok(Vec::new());
        }
        let preview = sources.len() + targets.len() <= MAX_PREVIEWS;
        let sources = sources
            .into_iter()
            .map(|entry| {
                self.client.check_cancelled()?;
                self.read_candidate(&entry.path, true, preview)
            })
            .collect::<Result<Vec<_>>>()?;
        let targets = targets
            .into_iter()
            .map(|entry| {
                self.client.check_cancelled()?;
                self.read_candidate(&entry.path, false, preview)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut by_hash = BTreeMap::<_, Vec<_>>::new();
        let mut source_counts = BTreeMap::<_, usize>::new();
        for target in &targets {
            by_hash.entry(target.digest).or_default().push(target);
        }
        for source in &sources {
            *source_counts.entry(source.digest).or_default() += 1;
        }
        let mut result = Vec::new();
        for source in &sources {
            if let Some(matches) = by_hash.get(&source.digest) {
                // Count both sides before limiting duplicate suggestions.
                let unique = matches.len() == 1 && source_counts.get(&source.digest) == Some(&1);
                if unique || result.len() + matches.len() <= MAX_COMPARISONS {
                    result.extend(matches.iter().map(|target| {
                        let mut pair = source.pair(target, 100);
                        pair.recommended = unique;
                        pair
                    }));
                }
            }
        }
        let mut sources = sources
            .into_iter()
            .filter(|source| !by_hash.contains_key(&source.digest))
            .collect::<Vec<_>>();
        let mut targets = targets
            .into_iter()
            .filter(|target| !source_counts.contains_key(&target.digest))
            .collect::<Vec<_>>();
        let compare = sources.len().saturating_mul(targets.len()) <= MAX_COMPARISONS
            && sources.len() + targets.len() <= MAX_PREVIEWS;
        if !sources.is_empty() && !targets.is_empty() && (compare || staging) {
            if compare && !preview {
                for (candidates, source) in [(&mut sources, true), (&mut targets, false)] {
                    for candidate in candidates {
                        self.client.check_cancelled()?;
                        let updated = self.read_candidate(candidate.path, source, true)?;
                        ensure!(
                            updated.digest == candidate.digest,
                            "Move candidate changed. Refresh first."
                        );
                        *candidate = updated;
                    }
                }
            }
            let name = |entry: &Candidate<'_>| {
                entry
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_lowercase()
            };
            let mut by_name = BTreeMap::<_, Vec<_>>::new();
            if !compare {
                for target in &targets {
                    by_name.entry(name(target)).or_default().push(target);
                }
            }
            for source in &sources {
                self.client.check_cancelled()?;
                if compare {
                    for target in &targets {
                        let similarity = source.similarity(target);
                        if similarity >= MIN_SIMILARITY {
                            result.push(source.pair(target, similarity));
                        } else if staging && name(source) == name(target) {
                            result.push(source.pair(target, 0));
                        }
                    }
                } else if let Some(matches) = by_name.get(&name(source))
                    && (matches.len() == 1 || result.len() + matches.len() <= MAX_COMPARISONS)
                {
                    result.extend(matches.iter().map(|target| source.pair(target, 0)));
                }
            }
        }
        if !staging {
            let mut scores = BTreeMap::<PathBuf, (u8, u8)>::new();
            for pair in &result {
                for path in [&pair.source, &pair.destination] {
                    let (first, second) = scores.entry(path.clone()).or_default();
                    if pair.similarity > *first {
                        *second = *first;
                        *first = pair.similarity;
                    } else {
                        *second = (*second).max(pair.similarity);
                    }
                }
            }
            for pair in result.iter_mut().filter(|pair| !pair.exact()) {
                pair.recommended = [&pair.source, &pair.destination].into_iter().all(|path| {
                    scores.get(path).is_some_and(|(first, second)| {
                        pair.similarity == *first
                            && first.saturating_sub(*second) >= RECOMMENDATION_MARGIN
                    })
                });
            }
        }
        let states = selected
            .iter()
            .map(|entry| (entry.path.as_path(), entry.state))
            .collect::<BTreeMap<_, _>>();
        let mut hashes = BTreeMap::new();
        for pair in &mut result {
            for (path, hash) in [
                (&pair.source, &mut pair.source_properties),
                (&pair.destination, &mut pair.destination_properties),
            ] {
                if let Some(saved) = hashes.get(path) {
                    *hash = *saved;
                    continue;
                }
                let state = *states
                    .get(path.as_path())
                    .context("Missing rename candidate")?;
                let properties = self.rename_properties(path, state)?;
                *hash = properties_hash(&properties)?;
                hashes.insert(path.clone(), *hash);
            }
        }
        result.sort_by_key(|pair| {
            std::cmp::Reverse((
                pair.exact(),
                pair.similarity > 0,
                pair.same_name(),
                pair.similarity,
            ))
        });
        Ok(result)
    }

    fn rename_properties(&mut self, path: &Path, state: State) -> Result<Properties> {
        if state == State::Unversioned {
            return Ok(Properties::new());
        }
        let revision = if state == State::Deleted {
            Revision::Base
        } else {
            Revision::Working
        };
        self.client.properties(text(path)?, revision)
    }

    fn move_properties(&mut self, pair: &RenamePair, selected: &[Entry]) -> Result<MoveProperties> {
        let state = |path: &Path| {
            selected
                .iter()
                .find(|entry| entry.path == path)
                .map(|entry| entry.state)
                .context("Missing move endpoint")
        };
        let source = self.rename_properties(&pair.source, state(&pair.source)?)?;
        let target_state = state(&pair.destination)?;
        let destination = self.rename_properties(&pair.destination, target_state)?;
        ensure!(
            properties_hash(&source)? == pair.source_properties
                && properties_hash(&destination)? == pair.destination_properties,
            "Move properties changed. Review {} and {} again.",
            pair.source.display(),
            pair.destination.display()
        );
        let mut merged = source.clone();
        if !destination.is_empty() {
            let base = self
                .client
                .properties(text(&pair.source)?, Revision::Base)?;
            for (name, value) in &destination {
                ensure!(
                    source.get(name) == base.get(name) || source.get(name) == Some(value),
                    "Conflicting property {name} on {} and {}",
                    pair.source.display(),
                    pair.destination.display()
                );
                merged.insert(name.clone(), value.clone());
            }
        }
        Ok(MoveProperties {
            source,
            destination: (target_state == State::Added).then_some(destination),
            merged,
        })
    }

    fn deleted_parents(&mut self, source: &Path) -> Result<Vec<PathBuf>> {
        let mut deleted = Vec::new();
        for parent in source.ancestors().skip(1) {
            if parent == self.root || parent.is_dir() {
                break;
            }
            let Some(entry) = self.local_entry(parent)? else {
                break;
            };
            if entry.state != State::Deleted {
                break;
            }
            ensure!(
                entry.directory
                    && entry.versioned
                    && entry.partner().is_none()
                    && !entry.copied
                    && !entry.switched
                    && !entry.external
                    && entry.conflict.is_none(),
                "Cannot safely restore the deleted parent {}",
                parent.display()
            );
            crate::operations::verify_absent(parent)?;
            deleted.push(parent.to_owned());
        }
        Ok(deleted)
    }

    pub(crate) fn validate_rename(&mut self, pair: &RenamePair, selected: &[Entry]) -> Result<()> {
        let eligible =
            |entry: &Entry| !entry.directory && !entry.copied && entry.partner().is_none();
        ensure!(
            selected.iter().any(|entry| entry.path == pair.source
                && eligible(entry)
                && matches!(entry.state, State::Missing | State::Deleted)
                && entry.stamp.is_none())
                && selected.iter().any(|entry| entry.path == pair.destination
                    && eligible(entry)
                    && matches!(entry.state, State::Added | State::Unversioned))
                && !pair.source.try_exists()?
                && self.read_candidate(&pair.source, true, false)?.digest == pair.source_hash
                && self.read_candidate(&pair.destination, false, false)?.digest
                    == pair.destination_hash,
            "The proposed move from {} to {} changed. Refresh before continuing.",
            pair.source.display(),
            pair.destination.display()
        );
        self.move_properties(pair, selected)?;
        self.deleted_parents(&pair.source)?;
        Ok(())
    }

    pub(crate) fn schedule_rename(
        &mut self,
        pair: &RenamePair,
        selected: &mut [Entry],
    ) -> Result<()> {
        self.client.check_cancelled()?;
        let source = &pair.source;
        let destination = &pair.destination;
        let properties = self.move_properties(pair, selected)?;
        let parents = self.deleted_parents(source)?;
        let original = selected
            .iter()
            .find(|entry| entry.path == *source)
            .context("Missing move source")?;
        let was_deleted = original.state == State::Deleted;
        let changelist = original.changelist.clone();
        let target = selected
            .iter_mut()
            .find(|entry| entry.path == *destination)
            .context("Missing move target")?;
        let old_stamp = target.stamp;
        stamp(target)?;
        ensure!(
            old_stamp == target.stamp && !source.try_exists()?,
            "Move changed on disk"
        );
        if pair.source_hash != pair.destination_hash {
            invalidate_timestamp(target)?;
        }
        // Cancellation must not interrupt a local metadata move between unscheduling
        // the target and restoring its properties, including the recovery path.
        self.client.defer_cancellation(|client| {
            let mut unscheduled = false;
            let mut restored = false;
            let mut moved = false;
            let result = (|| -> Result<()> {
                // A recursive revert would also cancel moves already recorded for siblings.
                for parent in parents.iter().rev() {
                    if deleted(client, parent)? {
                        client.revert(std::slice::from_ref(parent), Depth::Empty, true)?;
                    }
                }
                if properties.destination.is_some() {
                    client.revert(std::slice::from_ref(destination), Depth::Empty, true)?;
                    unscheduled = true;
                }
                if was_deleted && deleted(client, source)? {
                    client.revert(std::slice::from_ref(source), Depth::Empty, true)?;
                    restored = true;
                }
                client.rename(source, destination, true)?;
                moved = true;
                restore_properties(client, destination, &properties.merged)?;
                let list = if target.changelist.is_empty() {
                    &changelist
                } else {
                    &target.changelist
                };
                if !list.is_empty() {
                    client.changelist(std::slice::from_ref(destination), Some(list))?;
                }
                if let Some(parent) = parents.last() {
                    crate::operations::verify_absent(parent)?;
                    client.delete(std::slice::from_ref(parent), false, true)?;
                }
                Ok(())
            })();
            if let Err(error) = result {
                let recover = (|| -> Result<()> {
                    if moved {
                        for parent in parents.iter().rev() {
                            if deleted(client, parent)? {
                                client.revert(std::slice::from_ref(parent), Depth::Empty, true)?;
                            }
                        }
                        client.revert(
                            &[source.clone(), destination.clone()],
                            Depth::Empty,
                            true,
                        )?;
                        if !was_deleted {
                            restore_properties(client, source, &properties.source)?;
                            if !changelist.is_empty() {
                                client
                                    .changelist(std::slice::from_ref(source), Some(&changelist))?;
                            }
                        }
                    }
                    if let Some(parent) = parents.last() {
                        if !deleted(client, parent)? {
                            crate::operations::verify_absent(parent)?;
                            client.delete(std::slice::from_ref(parent), false, true)?;
                        }
                    } else if restored {
                        client.delete(std::slice::from_ref(source), false, true)?;
                    }
                    if unscheduled && let Some(original) = &properties.destination {
                        client.add(destination, Depth::Empty)?;
                        restore_properties(client, destination, original)?;
                        if !target.changelist.is_empty() {
                            client.changelist(
                                std::slice::from_ref(destination),
                                Some(&target.changelist),
                            )?;
                        }
                    }
                    Ok(())
                })();
                if let Err(recovery) = recover {
                    bail!(
                        "Move failed. {error:#}\nCheck SVN scheduling before retrying. {recovery:#}"
                    );
                }
                return Err(error);
            }
            Ok(())
        })
    }
}

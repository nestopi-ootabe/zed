use crate::{
    operations::{WorkingCopy, stamp, text},
    *,
};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
};

const PREVIEW_LIMIT: usize = 128 * 1024;
const MAX_COMPARISONS: usize = 4096;
const MAX_PREVIEWS: usize = 128;
const MAX_PREVIEW_LINES: usize = 4096;
const MIN_SIMILARITY: u8 = 65;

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

    pub(crate) fn rename_candidates(
        &mut self,
        selected: &[Entry],
        staging: bool,
    ) -> Result<Vec<RenamePair>> {
        let eligible = |entry: &&Entry| {
            !entry.directory
                && entry.partner().is_none()
                && !entry.copied
                && !entry.conflicted
                && !entry.switched
                && !entry.external
        };
        let sources = selected
            .iter()
            .filter(eligible)
            .filter(|entry| {
                matches!(entry.state, State::Missing | State::Deleted)
                    && entry.stamp.is_none()
                    && (entry.state == State::Missing
                        || entry.path.parent().is_some_and(Path::is_dir))
            })
            .collect::<Vec<_>>();
        let targets = selected
            .iter()
            .filter(eligible)
            .filter(|entry| {
                matches!(entry.state, State::Added | State::Unversioned) && entry.stamp.is_some()
            })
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
        let mut source_hashes = BTreeSet::new();
        for target in &targets {
            by_hash.entry(target.digest).or_default().push(target);
        }
        let mut result = Vec::new();
        for source in &sources {
            source_hashes.insert(source.digest);
            if let Some(matches) = by_hash.get(&source.digest) {
                // Duplicate generated files can otherwise create a quadratic number of checkboxes.
                if matches.len() == 1 || result.len() + matches.len() <= MAX_COMPARISONS {
                    result.extend(matches.iter().map(|target| source.pair(target, 100)));
                }
            }
        }
        let mut sources = sources
            .into_iter()
            .filter(|source| !by_hash.contains_key(&source.digest))
            .collect::<Vec<_>>();
        let mut targets = targets
            .into_iter()
            .filter(|target| !source_hashes.contains(&target.digest))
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
        result.sort_by_key(|pair| std::cmp::Reverse(pair.similarity));
        Ok(result)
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
                && (pair.source.parent().is_some_and(Path::is_dir)
                    || selected
                        .iter()
                        .any(|entry| entry.path == pair.source && entry.state == State::Missing))
                && self.read_candidate(&pair.source, true, false)?.digest == pair.source_hash
                && self.read_candidate(&pair.destination, false, false)?.digest
                    == pair.destination_hash,
            "The proposed move from {} to {} changed. Refresh before continuing.",
            pair.source.display(),
            pair.destination.display()
        );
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
        let deleted = selected
            .iter()
            .any(|entry| entry.path == *source && entry.state == State::Deleted);
        let target = selected
            .iter_mut()
            .find(|entry| entry.path == *destination)
            .context("Missing move target")?;
        let properties = if target.state == State::Added {
            Some(
                self.client
                    .properties(text(destination)?, Revision::Working)?,
            )
        } else {
            None
        };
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
                if properties.is_some() {
                    client.revert(std::slice::from_ref(destination), Depth::Empty, true)?;
                    unscheduled = true;
                }
                if deleted {
                    client.revert(std::slice::from_ref(source), Depth::Empty, true)?;
                    restored = true;
                }
                client.rename(source, destination, true)?;
                moved = true;
                if let Some(properties) = &properties {
                    for (key, value) in properties {
                        client.set_property(destination, key, Some(value))?;
                    }
                }
                if !target.changelist.is_empty() {
                    client
                        .changelist(std::slice::from_ref(destination), Some(&target.changelist))?;
                }
                Ok(())
            })();
            if let Err(error) = result {
                let recover = (|| -> Result<()> {
                    if moved {
                        client.revert(
                            &[source.clone(), destination.clone()],
                            Depth::Empty,
                            true,
                        )?;
                    }
                    if restored {
                        client.delete(std::slice::from_ref(source), false, true)?;
                    }
                    if unscheduled && let Some(properties) = properties {
                        client.add(destination, Depth::Empty)?;
                        let current = client.properties(text(destination)?, Revision::Working)?;
                        stash::set_properties(client, destination, &current, &properties)?;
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

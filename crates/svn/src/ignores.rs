use crate::{
    Client, IgnorePreview, Operation, Reply, State,
    operations::{WorkingCopy, hash, read, write_file},
    paths,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    ops::Range,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const MAX_CONFIG: usize = 4 * 1024 * 1024;

struct PreviewScan {
    deadline: Instant,
    remaining: usize,
    result: IgnorePreview,
}

impl PreviewScan {
    fn done(&mut self) -> bool {
        self.result.truncated |=
            self.remaining == 0 || self.result.paths.len() >= 50 || Instant::now() >= self.deadline;
        self.result.truncated
    }

    fn include(
        &mut self,
        path: &Path,
        versioned: bool,
        matcher: &crate::IgnoreMatcher<'_>,
    ) -> Result<bool> {
        self.remaining = self.remaining.saturating_sub(1);
        let metadata = fs::symlink_metadata(path)?;
        if paths::is_link(&metadata) || (metadata.is_dir() && path.join(".svn").try_exists()?) {
            self.result.skipped = true;
            return Ok(false);
        }
        if !versioned && matcher.matches(path.file_name().context("Missing file name")?)? {
            self.result.paths.push(path.to_owned());
            return Ok(false);
        }
        Ok(metadata.is_dir())
    }

    fn unversioned(
        &mut self,
        client: &Client<'_>,
        mut directories: Vec<PathBuf>,
        patterns: &[String],
        pattern: &str,
    ) -> Result<()> {
        let ignored = client.ignore_matcher(patterns)?;
        let matcher = client.ignore_matcher(&[pattern.to_owned()])?;
        while let Some(directory) = directories.pop() {
            if self.done() {
                break;
            }
            let Ok(children) = fs::read_dir(&directory) else {
                self.result.skipped = true;
                continue;
            };
            for child in children {
                client.check_cancelled()?;
                if self.done() {
                    return Ok(());
                }
                let Ok(child) = child else {
                    self.result.skipped = true;
                    self.remaining -= 1;
                    continue;
                };
                let name = child.file_name();
                if name.eq_ignore_ascii_case(".svn") || ignored.matches(&name)? {
                    self.remaining -= 1;
                    continue;
                }
                let path = child.path();
                match self.include(&path, false, &matcher) {
                    Ok(true) => directories.push(path),
                    Ok(false) => {}
                    Err(error) if error.is::<std::io::Error>() => self.result.skipped = true,
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }
}

impl WorkingCopy<'_> {
    pub(crate) fn preview_ignore(
        &mut self,
        root: &Path,
        pattern: &str,
        recursive: bool,
    ) -> Result<IgnorePreview> {
        let mut scan = PreviewScan {
            deadline: Instant::now() + Duration::from_secs(5),
            remaining: 20_000,
            result: IgnorePreview {
                paths: Vec::new(),
                truncated: false,
                skipped: false,
            },
        };
        let mut pending = vec![root.to_owned()];
        while let Some(directory) = pending.pop() {
            self.client.check_cancelled()?;
            if scan.done() {
                break;
            }
            let (entries, truncated) =
                match self
                    .client
                    .preview_children(&directory, scan.remaining, scan.deadline)
                {
                    Ok(result) => result,
                    Err(error) if directory != root => {
                        self.client.check_cancelled()?;
                        log::warn!(
                            "Skipped {} in ignore preview: {error:#}",
                            directory.display()
                        );
                        scan.result.skipped = true;
                        continue;
                    }
                    Err(error) => return Err(error),
                };
            let mut unversioned = Vec::new();
            let matcher = self.client.ignore_matcher(&[pattern.to_owned()])?;
            for entry in entries {
                if entry.path == directory {
                    continue;
                }
                self.client.check_cancelled()?;
                if scan.done() {
                    break;
                }
                if entry.external || entry.switched || !entry.path.starts_with(root) {
                    scan.result.skipped = true;
                    scan.remaining -= 1;
                    continue;
                }
                if matches!(
                    entry.state,
                    State::Deleted | State::Missing | State::Ignored | State::Obstructed
                ) || (entry.versioned && !entry.directory)
                {
                    scan.remaining -= 1;
                    continue;
                }
                match scan.include(&entry.path, entry.versioned, &matcher) {
                    Ok(true) if recursive && entry.versioned => pending.push(entry.path),
                    Ok(true) if recursive => unversioned.push(entry.path),
                    Ok(_) => {}
                    Err(error) if error.is::<std::io::Error>() => scan.result.skipped = true,
                    Err(error) => return Err(error),
                }
            }
            drop(matcher);
            scan.result.truncated |= truncated;
            if !unversioned.is_empty() && !scan.done() {
                let ignored = self.ignored_names(&directory)?;
                scan.unversioned(&self.client, unversioned, &ignored, pattern)?;
            }
        }
        self.client.check_cancelled()?;
        scan.done();
        scan.result
            .paths
            .sort_by_cached_key(|path| paths::path_key(path));
        Ok(scan.result)
    }
}

fn validate(input: &str) -> Result<()> {
    ensure!(input.len() <= 256 * 1024, "Ignore patterns exceed 256 KiB");
    ensure!(
        !input
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\t' | '\n' | '\r')),
        "Invalid control character in ignore patterns"
    );
    Ok(())
}

pub fn folder_patterns(input: &str) -> Result<String> {
    validate(input)?;
    Ok(input
        .split(['\r', '\n'])
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n"))
}

struct Settings {
    value: Option<String>,
    lines: Option<Range<usize>>,
    insertion: Option<usize>,
}

impl Settings {
    fn parse(text: &str) -> Result<Self> {
        let content = text.strip_prefix('\u{feff}').unwrap_or(text);
        ensure!(
            !content.contains('\0') && !content.replace("\r\n", "").contains('\r'),
            "Unsupported Subversion config file format"
        );
        let mut offset = text.len() - content.len();
        let mut settings = Self {
            value: None,
            lines: None,
            insertion: None,
        };
        let mut section = false;
        let mut continuing = false;
        for line in content.split_inclusive('\n') {
            let start = offset;
            offset += line.len();
            let trimmed = line.trim_ascii();
            if continuing && !trimmed.is_empty() && line.starts_with([' ', '\t', '\x0c', '\x0b']) {
                if let Some(lines) = settings.lines.as_mut() {
                    lines.end = offset;
                }
                if let Some(value) = settings.value.as_mut() {
                    value.push(' ');
                    value.push_str(trimmed);
                }
                continue;
            }
            continuing = false;
            if line.starts_with('[') {
                let (name, _) = line
                    .split_once(']')
                    .context("Malformed section in Subversion config")?;
                section = name.eq_ignore_ascii_case("[miscellany");
                if section {
                    settings.insertion = Some(offset);
                }
            } else if section
                && !line.starts_with('#')
                && let Some((name, value)) = line.split_once(['=', ':'])
                && name.trim_ascii_end().eq_ignore_ascii_case("global-ignores")
            {
                ensure!(
                    settings.lines.is_none(),
                    "Multiple global-ignores entries. Resolve the duplicate in the Subversion config file."
                );
                settings.lines = Some(start..offset);
                settings.value = Some(value.trim_ascii().to_owned());
                continuing = true;
            }
        }
        Ok(settings)
    }

    fn apply(&self, text: &str, patterns: Option<String>) -> Result<String> {
        let mut output = text.to_owned();
        let newline = if text.contains("\r\n") || !text.contains('\n') {
            "\r\n"
        } else {
            "\n"
        };
        let Some(patterns) = patterns else {
            if let Some(lines) = &self.lines {
                output.replace_range(lines.clone(), "");
            }
            return Ok(output);
        };
        validate(&patterns)?;
        let patterns = patterns
            .split_ascii_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if self.value.as_deref().is_some_and(|old| {
            old.split_ascii_whitespace()
                .eq(patterns.split_ascii_whitespace())
        }) {
            return Ok(output);
        }
        ensure!(
            !patterns.to_ascii_lowercase().contains("%(global-ignores)s"),
            "global-ignores cannot reference itself. Enter the patterns directly."
        );
        let line = format!("global-ignores = {patterns}");
        if let Some(lines) = &self.lines {
            let suffix = if text
                .get(lines.clone())
                .is_some_and(|old| old.ends_with('\n'))
            {
                newline
            } else {
                ""
            };
            output.replace_range(lines.clone(), &format!("{line}{suffix}"));
        } else if let Some(offset) = self.insertion {
            let prefix = if text.get(..offset).is_some_and(|head| head.ends_with('\n')) {
                ""
            } else {
                newline
            };
            output.insert_str(offset, &format!("{prefix}{line}{newline}"));
        } else {
            if !text.is_empty() && text != "\u{feff}" && !text.ends_with('\n') {
                output.push_str(newline);
            }
            output.push_str(&format!("[miscellany]{newline}{line}{newline}"));
        }
        ensure!(
            output.len() <= MAX_CONFIG,
            "Subversion config exceeds 4 MiB"
        );
        ensure!(
            Self::parse(&output)?.value.as_deref() == Some(&patterns),
            "Unable to safely update global-ignores"
        );
        Ok(output)
    }
}

pub fn config_guard(
    storage: &Path,
    operation: &Operation,
    unversioned: bool,
) -> Result<Option<fs::File>> {
    let write = matches!(operation, Operation::WriteGlobalIgnores { .. });
    if !(write
        || matches!(operation, Operation::ReadGlobalIgnores)
        || unversioned && operation.mutates())
    {
        return Ok(None);
    }
    fs::create_dir_all(storage)?;
    let guard = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(storage.join("config.lock"))?;
    if write {
        guard.try_lock().context("Another SVN operation is using the Subversion config. Wait for it to finish and retry.")?;
    } else {
        guard.try_lock_shared().context(
            "Another Zed window is updating the Subversion config. Retry when it finishes.",
        )?;
    }
    Ok(Some(guard))
}

pub fn global(client: &mut Client<'_>, path: &Path, operation: Operation) -> Result<Reply> {
    let bytes = match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file() && !paths::is_link(&metadata),
                "Cannot edit a linked Subversion config"
            );
            Some(read(path, MAX_CONFIG)?)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let text = std::str::from_utf8(bytes.as_deref().unwrap_or_default())
        .context("Subversion config needs to be UTF-8")?;
    let fingerprint = bytes.as_deref().map(hash).unwrap_or_default();
    let settings = Settings::parse(text)?;
    match operation {
        Operation::ReadGlobalIgnores => Ok(Reply::GlobalIgnores {
            path: path.to_owned(),
            fingerprint,
            configured: settings.value,
            effective: client.default_ignores()?,
        }),
        Operation::WriteGlobalIgnores {
            fingerprint: expected,
            patterns,
        } => {
            ensure!(
                expected == fingerprint,
                "Subversion config changed. Reopen the editor before saving."
            );
            let output = settings.apply(text, patterns)?;
            if output != text {
                let parent = path
                    .parent()
                    .context("Missing Subversion config directory")?;
                fs::create_dir_all(parent)?;
                ensure!(
                    !paths::is_link(&fs::symlink_metadata(parent)?),
                    "Cannot write through a linked Subversion config directory"
                );
                client.check_cancelled()?;
                write_file(path, output.as_bytes(), bytes.as_deref())?;
            }
            Ok(Reply::Completed(format!(
                "Saved global-ignores in {}",
                path.display()
            )))
        }
        _ => bail!("Unexpected config operation"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_comments_other_sections_continuations_and_bom() -> Result<()> {
        let before = "\u{feff}# note\r\n[Miscellany]\r\n# global-ignores = *.old\r\n";
        let after = "\r\n# keep\r\nenable-auto-props = yes\r\n[other]\r\nglobal-ignores = custom";
        let original = format!("{before}GLOBAL-IGNORES: *.tmp\r\n  *.dll #*#\r\n{after}");
        let config = Settings::parse(&original)?;
        assert_eq!(config.value.as_deref(), Some("*.tmp *.dll #*#"));
        assert_eq!(
            config.apply(&original, Some("*.tmp\n*.dll\n#*#".into()))?,
            original
        );
        assert_eq!(
            config.apply(&original, Some("*.tmp\n生成物\n#*#".into()))?,
            format!("{before}global-ignores = *.tmp 生成物 #*#\r\n{after}")
        );
        assert_eq!(config.apply(&original, None)?, format!("{before}{after}"));
        Ok(())
    }

    #[test]
    fn supports_new_config_empty_override_and_section_without_newline() -> Result<()> {
        for text in [
            "",
            "[auth]\n# comment",
            "[miscellany]",
            "[miscellany]\n[auth]\n",
        ] {
            let config = Settings::parse(text)?;
            let result = config.apply(text, Some(String::new()))?;
            assert_eq!(Settings::parse(&result)?.value.as_deref(), Some(""));
            assert_eq!(config.apply(text, None)?, text);
        }
        assert!(Settings::parse("[miscellany]\nglobal-ignores = x\nglobal-ignores = y").is_err());
        assert!(validate("a\0b").is_err());
        Ok(())
    }
}

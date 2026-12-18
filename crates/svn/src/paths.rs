use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

pub fn normalize(path: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(text) = path.to_str() {
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        return PathBuf::from(
            text.strip_prefix(r"\\?\")
                .unwrap_or(text)
                .replace('/', "\\"),
        );
    }
    path.to_path_buf()
}

pub fn path_key(path: &Path) -> String {
    let value = normalize(path).to_string_lossy().into_owned();
    if cfg!(windows) {
        value.to_lowercase()
    } else {
        value
    }
}

pub fn discover(directory: &Path) -> Result<Option<PathBuf>> {
    if !directory.is_absolute() || !directory.is_dir() {
        return Ok(None);
    }
    for candidate in directory.ancestors() {
        match fs::symlink_metadata(candidate.join(".svn")) {
            Ok(metadata) if metadata.is_dir() && !is_link(&metadata) => {
                if candidate.join(".svn/wc.db").is_file() {
                    return Ok(Some(normalize(&candidate.canonicalize()?)));
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(None)
}

pub fn check_checkout_path(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute() && path.file_name().is_some(),
        "Choose an absolute checkout folder"
    );
    ensure!(
        !path
            .components()
            .any(|part| matches!(part, Component::ParentDir)
                || part.as_os_str().eq_ignore_ascii_case(".svn")),
        "Choose a checkout folder outside Subversion metadata"
    );
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_dir() && !is_link(&metadata),
                    "Cannot check out through {}",
                    ancestor.display()
                );
                ensure!(
                    !ancestor.join(".svn").try_exists()?,
                    "Choose a destination outside the existing working copy at {}",
                    ancestor.display()
                );
            }
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
    }
    ensure!(
        !path.try_exists()? || path.read_dir()?.next().transpose()?.is_none(),
        "Choose a new or empty folder"
    );
    Ok(())
}

pub(crate) fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    metadata.is_symlink()
}

pub fn relative_path(root: &Path, path: &Path) -> Result<PathBuf> {
    let path = normalize(path);
    let relative = if path.is_absolute() {
        path.strip_prefix(normalize(root))
            .context("Path is outside this working copy")?
    } else {
        path.as_path()
    };
    for part in relative.components() {
        let Component::Normal(name) = part else {
            bail!("Unsafe SVN path {}", path.display())
        };
        let name = name.to_str().context("Non-UTF-8 path")?;
        ensure!(
            !name.contains([':', '\\', '\0'])
                && !name.ends_with([' ', '.'])
                && !name.eq_ignore_ascii_case(".svn")
                && !name.eq_ignore_ascii_case("_svn"),
            "Unsafe SVN path {}",
            path.display()
        );
        let stem = name
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        ensure!(
            !matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            ) && !(stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.ends_with(|character: char| character.is_ascii_digit())),
            "Reserved file name {name}"
        );
    }
    Ok(relative.to_path_buf())
}

pub fn target_path(root: &Path, path: &Path) -> Result<PathBuf> {
    ensure!(root.is_absolute(), "Invalid working copy path");
    let relative = relative_path(root, path)?;
    let mut target = root.to_path_buf();
    for part in relative.components() {
        target.push(part);
        match fs::symlink_metadata(&target) {
            Ok(metadata) => {
                ensure!(
                    !is_link(&metadata),
                    "Refusing to cross a link at {}",
                    target.display()
                );
                ensure!(
                    !metadata.is_dir() || !target.join(".svn").exists(),
                    "Nested working copy at {}",
                    target.display()
                );
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_only_visits_ancestors() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let root = folder.path().join("project");
        fs::create_dir_all(root.join("src/nested"))?;
        fs::create_dir(root.join(".svn"))?;
        fs::write(root.join(".svn/wc.db"), [])?;
        assert!(check_checkout_path(&root.join("src/nested/new")).is_err());
        assert!(check_checkout_path(&root.join(".svn/not-a-checkout")).is_err());
        check_checkout_path(&folder.path().join("checkout"))?;
        assert!(check_checkout_path(folder.path()).is_err());
        assert_eq!(discover(folder.path())?, None);
        assert_eq!(
            discover(&root.join("src/nested"))?,
            Some(normalize(&root.canonicalize()?))
        );
        for path in [
            "../a",
            "a/../x",
            ".sVn/entries",
            "a:alternate",
            "NUL.txt",
            "x /y",
            "COM2",
        ] {
            assert!(target_path(&root, Path::new(path)).is_err(), "{path}");
        }
        Ok(())
    }
}

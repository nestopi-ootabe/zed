use super::{Folder, Root};
use anyhow::{Context as _, Result};
use gpui::{App, AppContext as _, WeakEntity};
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    fs,
    io::Write as _,
    os::windows::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use workspace::{Workspace, notifications::NotifyResultExt as _};

#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct Saved {
    nested: BTreeMap<PathBuf, String>,
    parents: BTreeMap<PathBuf, String>,
    pub selected: Option<PathBuf>,
}

pub(super) struct Session {
    pub file: PathBuf,
    workspace: WeakEntity<Workspace>,
    pub saved: RefCell<Saved>,
    sequence: Cell<u64>,
    writes: Arc<Mutex<u64>>,
}

pub(super) fn location(folders: &[Folder], workspace: Option<String>) -> Option<PathBuf> {
    let mut directories = folders
        .iter()
        .map(|folder| folder.directory.clone())
        .collect::<Vec<_>>();
    directories.sort_by_key(|path| svn::path_key(path));
    if let Some(id) = workspace {
        directories.push(PathBuf::from(id));
    }
    let (first, rest) = directories.split_first()?;
    let key = svn::data_key(first, rest);
    #[cfg(test)]
    let base = first.join(".test-svn-session");
    #[cfg(not(test))]
    let base = paths::data_dir().join("svn").join("workspaces");
    Some(base.join(format!("{key}.json")))
}

pub(super) fn read(file: &Path) -> Result<Saved> {
    match fs::read(file) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Saved::default()),
        Err(error) => Err(error.into()),
    }
}

// A new checkout at a previously approved path must not inherit permission.
fn marker(path: &Path) -> Option<String> {
    let metadata = fs::symlink_metadata(path.join(".svn/wc.db")).ok()?;
    if !metadata.is_file() || metadata.file_attributes() & 0x400 != 0 {
        return None;
    }
    Some(svn::data_key(
        path,
        &[PathBuf::from(metadata.creation_time().to_string())],
    ))
}

pub(super) struct Identity {
    marker: String,
    pub approval: String,
}

pub(super) fn identity(root: &Root) -> Option<Identity> {
    let marker = marker(&root.path)?;
    let mut folders = root
        .folders
        .iter()
        .map(|folder| folder.canonical.clone())
        .collect::<Option<Vec<_>>>()?;
    folders.sort();
    let approval = svn::data_key(Path::new(&marker), &folders);
    Some(Identity { marker, approval })
}

impl Saved {
    pub fn candidates(&self, folders: &[Folder]) -> Vec<(project::WorktreeId, PathBuf)> {
        let mut paths = Vec::new();
        for folder in folders.iter().filter(|folder| folder.settings.auto_detect) {
            for (path, expected) in &self.nested {
                if !path.is_absolute()
                    || !path.starts_with(&folder.directory)
                    || svn::relative_path(&folder.directory, path).is_err()
                {
                    continue;
                }
                let Ok(real) = path.canonicalize() else {
                    continue;
                };
                let Ok(parent) = folder.directory.canonicalize() else {
                    continue;
                };
                if real.starts_with(parent) && marker(&real).as_ref() == Some(expected) {
                    paths.push((folder.id, path.clone()));
                }
            }
        }
        paths
    }

    pub fn approved(&self, path: &Path, identity: &str) -> bool {
        self.parents.get(path).is_some_and(|key| key == identity)
    }

    pub fn remember(&mut self, parents: &[(PathBuf, String)]) {
        self.parents.extend(parents.iter().cloned());
    }

    pub fn update_roots(
        &mut self,
        roots: &[Root],
        identities: &collections::HashMap<PathBuf, Identity>,
    ) {
        self.nested = roots
            .iter()
            .flat_map(|root| {
                root.folders.iter().filter_map(|folder| {
                    let subpath = root.path.strip_prefix(folder.canonical.as_ref()?).ok()?;
                    let identity = identities.get(&root.path)?;
                    (!subpath.as_os_str().is_empty())
                        .then(|| (folder.directory.join(subpath), identity.marker.clone()))
                })
            })
            .collect();
        self.parents.retain(|path, key| {
            identities
                .get(path)
                .is_some_and(|identity| &identity.approval == key)
        });
    }

    pub fn revoke(&mut self) {
        self.parents.clear();
    }
}

impl Session {
    pub fn new(file: PathBuf, saved: Saved, workspace: WeakEntity<Workspace>) -> Self {
        Self {
            file,
            workspace,
            saved: RefCell::new(saved),
            sequence: Cell::new(0),
            writes: Default::default(),
        }
    }

    pub fn change(&self, cx: &mut App, change: impl FnOnce(&mut Saved)) {
        let mut saved = self.saved.borrow_mut();
        let previous = saved.clone();
        change(&mut saved);
        if previous == *saved {
            return;
        }
        let state = saved.clone();
        let file = self.file.clone();
        let writes = self.writes.clone();
        let sequence = self.sequence.get() + 1;
        self.sequence.set(sequence);
        let workspace = self.workspace.clone();
        let task = cx.background_spawn(async move {
            let mut latest = writes
                .lock()
                .map_err(|_| anyhow::anyhow!("SVN session lock failed"))?;
            if sequence <= *latest {
                return Ok(());
            }
            *latest = sequence;
            let parent = file.parent().context("Missing SVN session directory")?;
            fs::create_dir_all(parent)?;
            let mut pending = tempfile::NamedTempFile::new_in(parent)?;
            pending.write_all(&serde_json::to_vec(&state)?)?;
            pending.persist(file)?;
            anyhow::Ok(())
        });
        cx.spawn(async move |cx| {
            task.await
                .context("Could not save SVN workspace preferences")
                .notify_workspace_async_err(workspace, cx);
        })
        .detach();
    }
}

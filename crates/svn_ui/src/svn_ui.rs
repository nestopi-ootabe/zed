#![cfg(all(windows, target_pointer_width = "64"))]

mod browser;
mod commands;
mod dialog;
mod diff;
mod gutter;
mod lock_review;
mod panel;
#[path = "settings.rs"]
mod preferences;
#[cfg(test)]
mod tests;
mod tree;

use crate::{browser::Browser, panel::SvnPanel, preferences::SvnSettings};
use collections::HashMap;
use gpui::{App, AppContext as _, Context, Entity, Global, WeakEntity, Window, actions};
use project::{
    Project,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use settings::{Settings as _, SettingsLocation, SettingsStore};
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
};
pub use svn::run_worker;
use util::{ResultExt as _, rel_path::RelPath};
use workspace::{MultiWorkspace, MultiWorkspaceEvent, Workspace};

actions!(
    svn,
    [
        /// Show the SVN panel for the current project.
        TogglePanel,
        /// Focus the SVN filter.
        FocusFilter,
        /// Show changes in the SVN panel.
        ShowChanges,
        /// Browse the working copy in the SVN panel.
        ShowFiles,
        /// Look for a working copy around the current file or project.
        DetectWorkingCopy,
        /// Check out a repository to a new or empty local folder.
        Checkout,
        /// Edit the current user's global-ignores for all Subversion working copies.
        EditGlobalIgnores,
        /// Refresh local SVN changes.
        Refresh,
        /// Compare the active file against SVN BASE.
        Diff,
        /// Display SVN history for the active file.
        FileHistory,
        /// Show revision annotations for the active file.
        Blame,
        /// Commit checked SVN changes.
        Commit,
        /// Update this working copy to HEAD.
        Update,
        /// Check incoming changes and file locks.
        CheckLocks,
        /// Request a lock on the active file.
        Lock,
        /// Release the current working copy's lock on the active file.
        Unlock,
        /// Stash the checked SVN changes.
        Stash,
        /// Open working copy history.
        Log,
        /// Display local stashes.
        Stashes,
        /// Cancel the current SVN operation.
        Cancel,
    ]
);

pub fn default_key_bindings() -> Vec<gpui::KeyBinding> {
    use gpui::KeyBinding;
    let mut bindings = vec![
        KeyBinding::new("ctrl-enter", menu::Confirm, Some("SvnDialog > Editor")),
        KeyBinding::new("ctrl-enter", menu::Confirm, Some("SvnDialog")),
    ];
    for context in [
        "SvnDialog > Editor && mode == auto_height",
        "SvnPanel > Editor && mode == auto_height",
    ] {
        bindings.push(KeyBinding::new(
            "enter",
            editor::actions::Newline,
            Some(context),
        ));
    }
    for context in ["SvnPanel", "SvnPanel > Editor"] {
        let context = Some(context);
        bindings.extend([
            KeyBinding::new("ctrl-1", ShowChanges, context),
            KeyBinding::new("ctrl-2", ShowFiles, context),
            KeyBinding::new("ctrl-3", Log, context),
            KeyBinding::new("ctrl-4", Stashes, context),
            KeyBinding::new("ctrl-5", CheckLocks, context),
            KeyBinding::new("ctrl-f", FocusFilter, context),
            KeyBinding::new("ctrl-enter", Commit, context),
        ]);
    }
    for context in ["SvnLockReview", "SvnLockReview > Editor"] {
        bindings.push(KeyBinding::new("f5", Refresh, Some(context)));
        bindings.push(KeyBinding::new("ctrl-f", FocusFilter, Some(context)));
    }
    for context in [
        "SvnPanel",
        "SvnPanel > Editor",
        "SvnDiff",
        "SvnDiff > Editor",
    ] {
        bindings.extend([
            KeyBinding::new("f5", Refresh, Some(context)),
            KeyBinding::new("ctrl-u", Update, Some(context)),
        ]);
    }
    bindings
}

#[derive(Default)]
struct Registry {
    #[cfg(test)]
    test_requests: Vec<svn::Request>,
    #[cfg(test)]
    test_lock_failure: bool,
    repositories: HashMap<String, WeakEntity<browser::Repository>>,
    writes: HashMap<gpui::EntityId, usize>,
    transfers: HashMap<gpui::EntityId, (std::sync::Arc<svn::Job>, String)>,
    reservations: HashMap<PathBuf, bool>,
}

impl Global for Registry {}

impl Registry {
    fn reserve(&mut self, path: &Path, include_descendants: bool) -> anyhow::Result<()> {
        let key = PathBuf::from(svn::path_key(path));
        for (other, recursive) in &self.reservations {
            anyhow::ensure!(
                key != *other
                    && !(*recursive && key.starts_with(other))
                    && !(include_descendants && other.starts_with(&key)),
                "Another SVN operation is using {}. Wait for it to finish before retrying.",
                other.display()
            );
        }
        self.reservations.insert(key, include_descendants);
        Ok(())
    }

    fn release(&mut self, path: &Path) {
        self.reservations.remove(Path::new(&svn::path_key(path)));
    }

    fn begin_write(&mut self, id: gpui::EntityId) {
        *self.writes.entry(id).or_default() += 1;
    }

    fn end_write(&mut self, id: gpui::EntityId) {
        if let Some(count) = self.writes.get_mut(&id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.writes.remove(&id);
            }
        }
    }
}

fn resolve_path(path: &Path) -> std::io::Result<PathBuf> {
    for ancestor in path.ancestors() {
        match ancestor.canonicalize() {
            Ok(real) => {
                let mut result = svn::normalize(&real);
                if let Ok(relative) = path.strip_prefix(ancestor)
                    && !relative.as_os_str().is_empty()
                {
                    result.push(relative);
                }
                return Ok(result);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::from(std::io::ErrorKind::NotFound))
}

fn execute(
    backend: std::sync::Arc<svn::Backend>,
    request: svn::Request,
    job: std::sync::Arc<svn::Job>,
    cx: &mut App,
) -> gpui::Task<anyhow::Result<svn::Reply>> {
    #[cfg(test)]
    {
        drop((backend, job));
        let registry = cx.global_mut::<Registry>();
        registry.test_requests.push(request.clone());
        if registry.test_lock_failure
            && matches!(request.operation, svn::Operation::LockTargets { .. })
        {
            return gpui::Task::ready(Err(anyhow::anyhow!("Lock check failed")));
        }
        gpui::Task::ready(tests::response(&request))
    }
    #[cfg(not(test))]
    cx.background_spawn(async move { backend.execute(request, &job) })
}

#[derive(Clone, Debug, PartialEq)]
struct Folder {
    id: project::WorktreeId,
    canonical: Option<PathBuf>,
    directory: PathBuf,
    settings: SvnSettings,
}

#[derive(Clone)]
struct Root {
    path: PathBuf,
    folders: Vec<Folder>,
}

impl Root {
    fn trusted(&self, project: &Entity<Project>, cx: &mut App) -> bool {
        let Some(trust) = TrustedWorktrees::try_get_global(cx) else {
            return false;
        };
        let store = project.read(cx).worktree_store();
        let worktrees = project.read(cx).visible_worktrees(cx).collect::<Vec<_>>();
        let mut allowed = true;
        for worktree in worktrees {
            let tree = worktree.read(cx);
            let id = tree.id();
            if self.folders.iter().any(|folder| folder.id == id)
                || self.map(&tree.abs_path()).is_some()
            {
                allowed &= trust.update(cx, |trust, cx| trust.require_trust(&store, id, cx));
            }
        }
        allowed
    }

    fn needs_parent_approval(&self, cx: &App) -> bool {
        !project::project_settings::ProjectSettings::get_global(cx)
            .session
            .trust_all_worktrees
            && !self.folders.iter().any(|folder| {
                let directory = folder.canonical.as_deref().unwrap_or(&folder.directory);
                Path::new(&svn::path_key(&self.path)).starts_with(svn::path_key(directory))
            })
    }

    fn contains_file(&self, id: project::WorktreeId, path: &Path) -> bool {
        self.folders.iter().any(|folder| folder.id == id) && self.map(path).is_some()
    }

    fn map(&self, path: &Path) -> Option<PathBuf> {
        let normalized = svn::normalize(path);
        let map = |path: &Path, base: &Path, real: &Path| {
            let count = base.components().count();
            let prefix = path.components().take(count).collect::<PathBuf>();
            if svn::path_key(&prefix) != svn::path_key(base) {
                return None;
            }
            Some(real.join(path.components().skip(count).collect::<PathBuf>()))
        };
        if let Some(local) = map(&normalized, &self.path, &self.path) {
            return Some(local);
        }
        self.folders.iter().find_map(|folder| {
            let real = folder.canonical.as_ref()?;
            let path = map(&normalized, &svn::normalize(&folder.directory), real)?;
            map(&path, &self.path, &self.path)
        })
    }
}

#[derive(Default)]
struct Discovery {
    has_candidates: Cell<bool>,
    generation: Cell<u64>,
    explicit: RefCell<Vec<(project::WorktreeId, PathBuf)>>,
    previous: RefCell<Vec<Folder>>,
    approved_parents: RefCell<std::collections::BTreeSet<String>>,
    trust_all: Cell<bool>,
}

fn folders(project: &Entity<Project>, cx: &App) -> Vec<Folder> {
    let mut folders = Vec::new();
    if !SvnSettings::get_global(cx).enabled || !project.read(cx).is_local() {
        return folders;
    }

    let worktrees = project.read(cx).visible_worktrees(cx).collect::<Vec<_>>();
    for worktree in worktrees {
        let tree = worktree.read(cx);
        if tree.is_single_file() {
            continue;
        }
        let id = tree.id();
        let settings = SvnSettings::get(
            Some(SettingsLocation {
                worktree_id: id,
                path: RelPath::empty(),
            }),
            cx,
        )
        .clone();
        if !settings.enabled {
            continue;
        }
        folders.push(Folder {
            id,
            canonical: None,
            directory: worktree.read(cx).abs_path().to_path_buf(),
            settings,
        });
    }
    folders
}

fn detect(folders: Vec<Folder>, explicit: Vec<(project::WorktreeId, PathBuf)>) -> Vec<Root> {
    let mut roots: Vec<Root> = Vec::new();
    for mut folder in folders {
        let mut candidates = Vec::new();
        if folder.settings.auto_detect {
            candidates.push(folder.directory.clone());
        }
        candidates.extend(
            explicit
                .iter()
                .filter(|(id, _)| *id == folder.id)
                .map(|(_, path)| path.clone()),
        );
        candidates.sort();
        candidates.dedup();
        for candidate in candidates {
            if let Some(path) = svn::discover(&candidate).log_err().flatten() {
                if folder.canonical.is_none() {
                    folder.canonical = folder
                        .directory
                        .canonicalize()
                        .map(|path| svn::normalize(&path))
                        .log_err();
                }
                let key = svn::path_key(&path);
                if let Some(root) = roots
                    .iter_mut()
                    .find(|root| svn::path_key(&root.path) == key)
                {
                    if !root.folders.contains(&folder) {
                        root.folders.push(folder.clone());
                    }
                } else {
                    roots.push(Root {
                        path,
                        folders: vec![folder.clone()],
                    });
                }
            }
        }
    }
    roots
}

fn active_path(workspace: &Workspace, cx: &App) -> Option<(project::WorktreeId, PathBuf)> {
    if let Some(review) = workspace.active_item_as::<lock_review::LockReview>(cx) {
        return review.read(cx).location(cx);
    }
    if let Some(view) = workspace.active_item_as::<diff::DiffView>(cx) {
        return view.read(cx).location(cx);
    }
    let path = workspace.active_item(cx)?.project_path(cx)?;
    let absolute = workspace
        .project()
        .read(cx)
        .worktree_store()
        .read(cx)
        .absolutize(&path, cx)?;
    Some((path.worktree_id, absolute))
}

fn displayed(workspace: &Workspace, cx: &App) -> bool {
    workspace
        .multi_workspace()
        .and_then(WeakEntity::upgrade)
        .is_none_or(|multi| {
            multi.read(cx).workspace().entity_id() == workspace.weak_handle().entity_id()
        })
}

fn remove_panel(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    if let Some(panel) = workspace.panel::<SvnPanel>(cx) {
        panel.update(cx, |panel, cx| panel.detach(window, cx));
        if let Some(explorer) = workspace.panel::<project_panel::ProjectPanel>(cx) {
            explorer.update(cx, |explorer, cx| explorer.set_entry_extension(None, cx));
        }
        workspace.remove_panel(&panel, window, cx);
    }
}

fn discover_workspace(
    workspace: &mut Workspace,
    manual: bool,
    discovery: &Rc<Discovery>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let folders = folders(workspace.project(), cx);
    discovery.trust_all.set(
        project::project_settings::ProjectSettings::get_global(cx)
            .session
            .trust_all_worktrees,
    );
    discovery.previous.replace(folders.clone());
    let current = discovery.generation.get().wrapping_add(1);
    discovery.generation.set(current);
    if folders.is_empty() {
        discovery.has_candidates.set(false);
        discovery.approved_parents.borrow_mut().clear();
        discovery.explicit.borrow_mut().clear();
        remove_panel(workspace, window, cx);
        return;
    }
    let explicit = {
        let mut paths = discovery.explicit.borrow_mut();
        paths.retain(|(id, path)| {
            folders
                .iter()
                .any(|folder| folder.id == *id && path.starts_with(&folder.directory))
        });
        if manual {
            let active_file = active_path(workspace, cx);
            for folder in &folders {
                paths.push((folder.id, folder.directory.clone()));
                if let Some((id, file)) = &active_file
                    && *id == folder.id
                    && file.starts_with(&folder.directory)
                    && let Some(parent) = file.parent()
                {
                    paths.push((folder.id, parent.to_owned()));
                }
            }
            paths.sort();
            paths.dedup();
        }
        paths.clone()
    };
    let task = cx.background_spawn(async move { detect(folders, explicit) });
    let discovery = discovery.clone();
    cx.spawn_in(window, async move |workspace, cx| {
        let mut roots = task.await;
        if discovery.generation.get() != current {
            return;
        }
        discovery.has_candidates.set(!roots.is_empty());
        workspace
            .update_in(cx, |workspace, window, cx| {
                roots.retain(|root| root.trusted(workspace.project(), cx));
                discovery.approved_parents.borrow_mut().retain(|key| roots.iter().any(|root| &svn::path_key(&root.path) == key));
                let mut parents = Vec::new();
                roots.retain(|root| {
                    if root.needs_parent_approval(cx) && !discovery.approved_parents.borrow().contains(&svn::path_key(&root.path)) {
                        parents.push(root.path.clone());
                        false
                    } else {
                        true
                    }
                });
                let prompt = manual && !parents.is_empty() && displayed(workspace, cx);
                if prompt {
                    let paths = parents.iter().map(|path| path.display().to_string()).collect::<Vec<_>>().join("\n");
                    let answer = window.prompt(
                        gpui::PromptLevel::Warning,
                        "Enable SVN for the parent working copies?",
                        Some(&format!("SVN status and operations cover these folders, including files outside your project. Only continue if you trust their contents.\n\n{paths}")),
                        &["Enable for This Workspace", "Cancel"],
                        cx,
                    );
                    let discovery = discovery.clone();
                    cx.spawn_in(window, async move |workspace, cx| {
                        if matches!(answer.await, Ok(0)) && discovery.generation.get() == current {
                            discovery.approved_parents.borrow_mut().extend(parents.iter().map(|path| svn::path_key(path)));
                            workspace.update_in(cx, |workspace, window, cx| {
                                discover_workspace(workspace, true, &discovery, window, cx);
                            }).log_err();
                        }
                    }).detach();
                }
                if roots.is_empty() {
                    remove_panel(workspace, window, cx);
                    if manual && !prompt && displayed(workspace, cx) {
                        drop(window.prompt(
                            gpui::PromptLevel::Info,
                            if discovery.has_candidates.get() {
                                "Trust this project to use its SVN working copy."
                            } else {
                                "No SVN working copy was found."
                            },
                            None,
                            &["OK"],
                            cx,
                        ));
                    }
                    return;
                }
                let visible = displayed(workspace, cx);
                let panel = workspace.panel::<SvnPanel>(cx).unwrap_or_else(|| {
                    let weak = cx.weak_entity();
                    let project = workspace.project().clone();
                    let scope = workspace
                        .database_id()
                        .map(|id| format!("{id:?}"))
                        .unwrap_or_else(|| format!("{:?}", weak.entity_id()));
                    let panel = cx.new(|cx| SvnPanel::new(weak, project, scope, window, cx));
                    workspace.add_panel(panel.clone(), window, cx);
                    panel
                });
                let path = active_path(workspace, cx);
                let explorer = workspace.panel::<project_panel::ProjectPanel>(cx);
                panel.update(cx, |panel, cx| {
                    panel.set_roots(roots, path, visible, window, cx);
                    panel.connect_project_panel(explorer, cx);
                });
                if manual && !prompt && visible {
                    workspace.focus_panel::<SvnPanel>(window, cx);
                }
                cx.notify();
            })
            .log_err();
    })
    .detach();
}

fn observe_workspace(
    workspace: &mut Workspace,
    window: Option<&mut Window>,
    cx: &mut Context<Workspace>,
) {
    let Some(window) = window else { return };
    let project = workspace.project().clone();
    if !project.read(cx).is_local() {
        return;
    }
    let id = cx.entity_id();
    workspace.register_close_check(move |cx| {
        let registry = cx.global::<Registry>();
        if registry.writes.contains_key(&id) || registry.transfers.contains_key(&id) {
            Some("An SVN operation is writing changes. Wait for it to finish or cancel it before closing.".into())
        } else {
            None
        }
    });
    let discovery = Rc::new(Discovery::default());
    workspace.register_action({
        let discovery = discovery.clone();
        move |workspace, _: &DetectWorkingCopy, window, cx| {
            discover_workspace(workspace, true, &discovery, window, cx);
        }
    });
    workspace.register_action(|workspace, _: &Checkout, window, cx| {
        if SvnSettings::get_global(cx).enabled {
            commands::checkout(workspace, window, cx);
        }
    });
    workspace.register_action(|_, _: &EditGlobalIgnores, window, cx| {
        if SvnSettings::get_global(cx).enabled {
            commands::edit_global_ignores(window, cx);
        }
    });
    workspace.register_action_renderer(|div, workspace, _, cx| {
        use gpui::InteractiveElement as _;
        if let Some((job, destination)) = cx
            .global::<Registry>()
            .transfers
            .get(&cx.entity_id())
            .cloned()
        {
            return div.on_action(move |_: &Cancel, window, cx| {
                if job.cancelled() {
                    dialog::confirm_stop(job.clone(), &destination, window, cx);
                } else if let Err(error) = job.cancel() {
                    drop(window.prompt(
                        gpui::PromptLevel::Warning,
                        "Could not cancel the SVN operation",
                        Some(&format!("{error:#}")),
                        &["Close"],
                        cx,
                    ));
                }
            });
        }
        if workspace.panel::<SvnPanel>(cx).is_none() {
            return div;
        }
        let div = div.on_action(cx.listener(|workspace, _: &TogglePanel, window, cx| {
            workspace.toggle_panel_focus::<SvnPanel>(window, cx);
        }));
        commands::actions(div, cx)
    });
    cx.subscribe_in(&project, window, {
        let discovery = discovery.clone();
        move |workspace, _, event, window, cx| {
            if matches!(
                event,
                project::Event::WorktreeAdded(_)
                    | project::Event::WorktreeRemoved(_)
                    | project::Event::WorktreeOrderChanged
            ) && folders(workspace.project(), cx) != *discovery.previous.borrow()
            {
                discover_workspace(workspace, false, &discovery, window, cx);
            }
        }
    })
    .detach();
    if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
        let store = project.read(cx).worktree_store().downgrade();
        cx.subscribe_in(&trust, window, {
            let discovery = discovery.clone();
            move |workspace, _, event, window, cx| {
                let (TrustedWorktreesEvent::Trusted(target, _)
                | TrustedWorktreesEvent::Restricted(target, _)) = event;
                if target == &store && discovery.has_candidates.get() {
                    if matches!(event, TrustedWorktreesEvent::Restricted(..)) {
                        remove_panel(workspace, window, cx);
                    }
                    discover_workspace(workspace, false, &discovery, window, cx);
                }
            }
        })
        .detach();
    }
    cx.observe_global_in::<SettingsStore>(window, {
        let discovery = discovery.clone();
        move |workspace, window, cx| {
            if *discovery.previous.borrow() != folders(workspace.project(), cx)
                || (discovery.has_candidates.get()
                    && discovery.trust_all.get()
                        != project::project_settings::ProjectSettings::get_global(cx)
                            .session
                            .trust_all_worktrees)
            {
                discover_workspace(workspace, false, &discovery, window, cx);
            }
        }
    })
    .detach();
    discover_workspace(workspace, false, &discovery, window, cx);
}

pub fn init(cx: &mut App) {
    cx.set_global(Registry::default());
    cx.observe_new(observe_workspace).detach();
    cx.observe_new(|multi: &mut MultiWorkspace, window, cx| {
        let Some(window) = window else { return };
        let this = cx.entity();
        let mut previous = multi.workspace().downgrade();
        cx.subscribe_in(&this, window, move |multi, _, event, window, cx| {
            if (matches!(event, MultiWorkspaceEvent::ActiveWorkspaceChanged { .. })
                || matches!(event, MultiWorkspaceEvent::WorkspaceRemoved(id) if previous.entity_id() == *id))
                && let Some(old) = previous.upgrade()
                && let Some(panel) = old.read(cx).panel::<SvnPanel>(cx)
            {
                panel.update(cx, |panel, cx| panel.set_displayed(false, window, cx));
            }
            if let MultiWorkspaceEvent::ActiveWorkspaceChanged { .. } = event {
                previous = multi.workspace().downgrade();
                if let Some(panel) = multi.workspace().read(cx).panel::<SvnPanel>(cx) {
                    panel.update(cx, |panel, cx| panel.set_displayed(true, window, cx));
                }
                dialog::resume(multi.workspace(), window, cx);
            }
        })
        .detach();
    })
    .detach();
}

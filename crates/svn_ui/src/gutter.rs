use crate::*;
use buffer_diff::BufferDiff;
use editor::{Editor, MultiBuffer};
use gpui::Task;
use language::Buffer;
use project::ProjectItem as _;
use std::{sync::Arc, time::Duration};
use svn::{Operation, Reply, Request};

struct Marker {
    multi: WeakEntity<MultiBuffer>,
    diff: WeakEntity<BufferDiff>,
}

#[derive(Default)]
pub(crate) struct Gutter {
    task: Option<Task<()>>,
    base: Option<(PathBuf, Arc<str>)>,
    markers: Vec<Marker>,
}

impl Gutter {
    pub fn pause(&mut self) {
        self.task = None;
        self.base = None;
    }

    pub fn clear(&mut self, cx: &mut App) {
        self.pause();
        for marker in self.markers.drain(..) {
            if let (Some(multi), Some(diff)) = (marker.multi.upgrade(), marker.diff.upgrade()) {
                multi.update(cx, |multi, cx| multi.remove_diff(&diff, cx));
            }
        }
    }

    fn owned(&self, multi: &Entity<MultiBuffer>, diff: &Entity<BufferDiff>) -> bool {
        self.markers.iter().any(|marker| {
            marker.multi.entity_id() == multi.entity_id()
                && marker.diff.entity_id() == diff.entity_id()
        })
    }

    fn set(
        &mut self,
        multi: &Entity<MultiBuffer>,
        buffer: &Entity<Buffer>,
        base: Arc<str>,
        cx: &mut App,
    ) -> Option<Task<()>> {
        let snapshot = buffer.read(cx).snapshot();
        self.markers
            .retain(|marker| marker.multi.upgrade().is_some() && marker.diff.upgrade().is_some());
        let diff = if let Some(diff) = multi.read(cx).diff_for(snapshot.remote_id()) {
            if !self.owned(multi, &diff) {
                return None;
            }
            diff
        } else {
            let registry = buffer.read(cx).language_registry();
            let diff = cx.new(|cx| {
                let mut diff =
                    BufferDiff::new(&snapshot.text, snapshot.language().cloned(), registry, cx);
                diff.set_operations(Arc::new(buffer_diff::RestoreDiffOperations));
                diff
            });
            multi.update(cx, |multi, cx| multi.add_diff(diff.clone(), cx));
            self.markers.push(Marker {
                multi: multi.downgrade(),
                diff: diff.downgrade(),
            });
            diff
        };
        Some(diff.update(cx, |diff, cx| {
            diff.set_base_text(Some(base), snapshot.text, cx)
        }))
    }
}

impl Browser {
    fn active_buffer(
        &self,
        path: &Path,
        cx: &App,
    ) -> Option<(Entity<MultiBuffer>, Entity<Buffer>)> {
        let workspace = self.workspace.upgrade()?;
        let editor = workspace.read(cx).active_item_as::<Editor>(cx)?;
        let multi = editor.read(cx).buffer().clone();
        let buffer = multi.read(cx).as_singleton()?;
        let project_path = buffer.read(cx).project_path(cx)?;
        if !self
            .root
            .folders
            .iter()
            .any(|folder| folder.id == project_path.worktree_id)
        {
            return None;
        }
        let project = self.project.read(cx);
        if project
            .git_store()
            .read(cx)
            .repository_and_path_for_project_path(&project_path, cx)
            .is_some()
        {
            return None;
        }
        let absolute = project
            .worktree_store()
            .read(cx)
            .absolutize(&project_path, cx)?;
        if self.root.map(&absolute)?.as_path() != path
            || buffer.read(cx).len() > self.settings.diff_limit
        {
            return None;
        }
        Some((multi, buffer))
    }

    pub fn schedule_gutter(&mut self, reload: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings.gutter {
            self.gutter.clear(cx);
            return;
        }
        if !self.monitoring() {
            return;
        }
        let Some(path) = self.active_path.clone() else {
            return;
        };
        if reload {
            self.gutter.base = None;
        }
        self.gutter.task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(180))
                .await;
            let state = this
                .read_with(cx, |this, cx| {
                    if !this.active || this.active_path.as_ref() != Some(&path) {
                        return None;
                    }
                    let (multi, buffer) = this.active_buffer(&path, cx)?;
                    let repo = this.repository.read(cx);
                    let identity = repo.identity()?;
                    let changed = repo
                        .snapshot
                        .entries
                        .binary_search_by(|entry| entry.path.cmp(&path))
                        .ok()
                        .and_then(|index| repo.snapshot.entries.get(index))
                        .is_some_and(|entry| entry.versioned && entry.changed());
                    let needed = changed || buffer.read(cx).is_dirty();
                    if !needed
                        && !multi
                            .read(cx)
                            .diff_for(buffer.read(cx).remote_id())
                            .is_some_and(|diff| this.gutter.owned(&multi, &diff))
                    {
                        return None;
                    }
                    let mut request = Request::new(
                        &this.root.path,
                        &paths::data_dir().join("svn"),
                        Operation::Base {
                            path: path.clone(),
                            limit: this.settings.diff_limit,
                        },
                    );
                    request.identity = Some(identity);
                    let cached = this
                        .gutter
                        .base
                        .as_ref()
                        .filter(|(cached, _)| cached == &path)
                        .map(|(_, base)| base.clone());
                    Some((
                        repo.backend.clone()?,
                        request,
                        cached,
                        needed,
                        repo.generation,
                    ))
                })
                .ok()
                .flatten();
            let Some((backend, request, cached, needed, generation)) = state else {
                return;
            };
            let base = if !needed {
                None
            } else if cached.is_some() {
                cached
            } else {
                let Some(task) = cx
                    .update(|_, cx| execute(backend, request, Arc::default(), cx))
                    .log_err()
                else {
                    return;
                };
                match task.await {
                    Ok(Reply::Base(text)) => text.map(Arc::<str>::from),
                    Ok(_) => return,
                    Err(error) => {
                        log::warn!(
                            "Cannot display SVN gutter for {}. {error:#}",
                            path.display()
                        );
                        return;
                    }
                }
            };
            let task = this
                .update(cx, |this, cx| {
                    if !this.active
                        || this.active_path.as_ref() != Some(&path)
                        || this.repository.read(cx).generation != generation
                    {
                        return None;
                    }
                    let (multi, buffer) = this.active_buffer(&path, cx)?;
                    let base = if let Some(base) = base {
                        this.gutter.base = Some((path, base.clone()));
                        base
                    } else {
                        if let Some(diff) = multi.read(cx).diff_for(buffer.read(cx).remote_id())
                            && this.gutter.owned(&multi, &diff)
                        {
                            multi.update(cx, |multi, cx| multi.remove_diff(&diff, cx));
                        }
                        return None;
                    };
                    this.gutter.set(&multi, &buffer, base, cx)
                })
                .ok()
                .flatten();
            if let Some(task) = task {
                task.await;
            }
        }));
    }
}

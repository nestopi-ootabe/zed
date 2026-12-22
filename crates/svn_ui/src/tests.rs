use super::*;
use crate::tree::{Page, Tree};
use anyhow::{Context as _, Result};
use fs::FakeFs;
use gpui::{TestAppContext, VisualTestContext};
use project::project_settings::ProjectSettings;
use serde_json::json;
use std::collections::BTreeSet;
use svn::{Entry, Info, Operation, Reply, Snapshot, State};

pub(super) fn response(request: &svn::Request) -> Result<Reply> {
    match &request.operation {
        Operation::ReadGlobalIgnores => Ok(Reply::GlobalIgnores {
            path: request.storage.join("test-config"),
            fingerprint: "original".into(),
            configured: Some("*.bak *.tmp".into()),
            effective: vec!["*.bak".into(), "*.tmp".into()],
        }),
        Operation::WriteGlobalIgnores { .. } => Ok(Reply::Completed("Saved".into())),
        Operation::Update { .. } => Ok(Reply::Completed("Updated".into())),
        Operation::PreviewUpdate { revision } => Ok(Reply::UpdatePreview {
            revision: *revision,
            changes: 1,
            fingerprint: [0; 32],
        }),
        Operation::Revert { .. } => Ok(Reply::DiscardBackupFailed {
            error: "Stash storage unavailable".into(),
            selection: request.selection.clone(),
            fingerprint: "reviewed".into(),
        }),
        Operation::DiscardWithoutBackup { .. } => Ok(Reply::Completed("Discarded".into())),
        Operation::Unlock(_) => Ok(Reply::Completed("Unlocked".into())),
        Operation::Inspect { path, remote: true } if request.root.ends_with("locks") => {
            let mut status = request.clone();
            status.operation = Operation::Status(svn::StatusOptions {
                remote: true,
                ..Default::default()
            });
            let Reply::Status(snapshot) = response(&status)? else {
                anyhow::bail!("Missing inspection status")
            };
            let entry = snapshot
                .entries
                .into_iter()
                .find(|entry| entry.path == *path)
                .context("Missing lock")?;
            Ok(Reply::Inspect {
                entry,
                properties: Default::default(),
            })
        }
        Operation::LockTargets { .. } => {
            let mut status = request.clone();
            status.operation = Operation::Status(svn::StatusOptions {
                remote: true,
                ..Default::default()
            });
            let Reply::Status(mut snapshot) = response(&status)? else {
                anyhow::bail!("Missing lock targets")
            };
            for entry in &mut snapshot.entries {
                entry.remote_checked = true;
            }
            Ok(Reply::LockTargets(snapshot.entries))
        }
        Operation::RenameCandidates { staging: true } => {
            let exact = request
                .selection
                .iter()
                .any(|entry| entry.stamp == Some((3, 1)));
            Ok(Reply::Candidates(vec![svn::RenamePair {
                source: request.root.join("old.txt"),
                destination: request.root.join("new.txt"),
                source_hash: [0; 32],
                destination_hash: [u8::from(!exact); 32],
                similarity: 100,
                recommended: exact,
                source_properties: [0; 32],
                destination_properties: [0; 32],
            }]))
        }
        Operation::Stage { .. } | Operation::StageExactMoves { .. } => {
            Ok(Reply::Completed("Scheduled".into()))
        }
        Operation::Unstage => Ok(Reply::Completed("Unstaged".into())),
        Operation::Commit(_) => Ok(Reply::Completed("Committed".into())),
        Operation::Status(options) => {
            let entry = Entry {
                path: request.root.join("changed.txt"),
                state: State::Modified,
                versioned: true,
                ..Default::default()
            };
            let mut entries = vec![entry];
            if options.remote {
                for (name, here) in [("own.txt", true), ("elsewhere.txt", false)] {
                    let lock = svn::Lock {
                        token: format!("token-{name}"),
                        owner: "same account".into(),
                        comment: "Editing".into(),
                        created_micros: 1,
                    };
                    entries.push(Entry {
                        path: request.root.join(name),
                        state: State::Normal,
                        versioned: true,
                        local_lock: here.then(|| lock.clone()),
                        remote_lock: Some(lock),
                        remote_checked: true,
                        ..Default::default()
                    });
                }
                entries.sort_by(|left, right| left.path.cmp(&right.path));
            }
            Ok(Reply::Status(Snapshot {
                info: Info {
                    repository_uuid: "repository".into(),
                    url: "file:///repo".into(),
                    working_copy_root: Some(request.root.clone()),
                    revision: 3,
                    ..Default::default()
                },
                entries,
                checked_millis: options.remote.then(svn::now_millis),
                incoming: options.remote && request.root.ends_with("incoming"),
            }))
        }
        Operation::Log { path, start, limit } => {
            if path
                .as_ref()
                .is_some_and(|path| path.ends_with("failed.txt"))
            {
                anyhow::bail!("History unavailable");
            }
            let revision = if let svn::Revision::Number(number) = start {
                *number
            } else {
                725
            };
            Ok(Reply::Log {
                base_revision: 3,
                last_changed: 2,
                entries: (1..=revision)
                    .rev()
                    .take(*limit as usize)
                    .map(|revision| svn::LogEntry {
                        revision,
                        author: "lee".into(),
                        date: "2026-03-12".into(),
                        message: "Subject\n\nDetails".into(),
                        paths: vec![svn::LogPath {
                            path: format!("/src/file-{revision}.rs"),
                            action: 'M',
                            directory: false,
                            copy_from: None,
                        }],
                    })
                    .collect(),
            })
        }
        Operation::Base { .. } => Ok(Reply::Base(Some("Original\n".into()))),
        Operation::Diff { comparison, .. } if request.root.ends_with("folder-preview") => {
            let (path, before_label, after_label) = match comparison {
                svn::Comparison::Working(path) => (path.clone(), "BASE", "Working copy"),
                svn::Comparison::Historical { path, .. } if path.directory => (
                    request.root.join(path.path.trim_start_matches('/')),
                    "r2",
                    "r3",
                ),
                _ => anyhow::bail!("Unexpected folder comparison"),
            };
            Ok(Reply::Diff(svn::Diff {
                path,
                before_label: before_label.into(),
                after_label: after_label.into(),
                old_properties: [("svn:ignore".into(), b"*.sln\nSaved\n".to_vec())].into(),
                new_properties: [("svn:ignore".into(), b"*.sln\nBinaries\nSaved\n".to_vec())]
                    .into(),
                ..Default::default()
            }))
        }
        Operation::Diff {
            comparison: svn::Comparison::Working(path),
            ..
        } => Ok(Reply::Diff(svn::Diff {
            path: path.clone(),
            before: Some(b"first\nmiddle\nlast\n".to_vec()),
            after: Some(b"FIRST\r\nmiddle\r\nLAST\r\n".to_vec()),
            before_label: "BASE".into(),
            after_label: "Working copy".into(),
            editable: true,
            ..Default::default()
        })),
        Operation::RevertHunk {
            path,
            expected,
            base,
            hunk,
        } => Ok(Reply::Undo {
            path: path.clone(),
            expected: svn::replace_hunk(base, expected, hunk.clone())?,
            restore: expected.clone(),
        }),
        Operation::UndoHunk { .. } => Ok(Reply::Completed("Undo".into())),
        Operation::Stash(svn::StashAction::Create { .. }) => Ok(Reply::Completed("Saved".into())),
        Operation::Stash(svn::StashAction::Apply { paths, .. })
            if paths.iter().any(|path| path.ends_with("old/a")) =>
        {
            anyhow::bail!("Cannot apply old/a")
        }
        Operation::Stash(svn::StashAction::Apply { .. }) => Ok(Reply::Completed("Applied".into())),
        Operation::Stash(svn::StashAction::List) => Ok(Reply::Stashes {
            stashes: if request.root.ends_with("stash-browser") {
                [
                    ("manual", true, "Manual\nsecond line"),
                    ("automatic", false, "Backup"),
                ]
                .into_iter()
                .map(|(id, manual, message)| svn::StashSummary {
                    id: id.into(),
                    manual,
                    message: message.into(),
                    created_millis: 10,
                    revision: 3,
                    items: ["old", "old/a", "old/b"]
                        .into_iter()
                        .map(|path| svn::StashItem {
                            path: path.into(),
                            directory: path == "old",
                            state: State::Deleted,
                        })
                        .collect(),
                    move_partners: Default::default(),
                    copy_sources: Default::default(),
                    size: 20,
                })
                .collect()
            } else {
                Vec::new()
            },
            warnings: Vec::new(),
        }),
        _ => anyhow::bail!("Unexpected test operation"),
    }
}

pub(super) fn init_test(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let app_state = workspace::AppState::test(cx);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        project::trusted_worktrees::init(Default::default(), cx);
        editor::init(cx);
        workspace::init(app_state, cx);
        let mut settings = ProjectSettings::get_global(cx).clone();
        settings.session.trust_all_worktrees = true;
        ProjectSettings::override_global(settings, cx);
        init(cx);
        cx.bind_keys([
            gpui::KeyBinding::new("enter", menu::Confirm, Some("Editor")),
            gpui::KeyBinding::new("ctrl-enter", editor::actions::Newline, Some("Editor")),
            gpui::KeyBinding::new("ctrl-u", editor::actions::UndoSelection, Some("Editor")),
        ]);
        cx.bind_keys(default_key_bindings());
    });
}

pub(super) fn create_wc(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path.join(".svn"))?;
    std::fs::write(path.join(".svn/wc.db"), [])?;
    Ok(())
}

#[gpui::test]
async fn ordinary_projects_do_not_start_svn(cx: &mut TestAppContext) {
    let result = verify_plain_project(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn verify_plain_project(cx: &mut TestAppContext) -> Result<()> {
    init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("plain");
    create_wc(&root.join("nested"))?;
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(&root, json!({"nested":{},"ordinary.txt":"abc"}))
        .await;
    let project = Project::test(fs.clone(), [root.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project, window, cx)
    });
    cx.run_until_parked();
    fs.insert_file(root.join("ordinary.txt"), b"changed".to_vec())
        .await;
    cx.run_until_parked();
    multi.read_with(cx, |multi, cx| {
        assert!(multi.workspace().read(cx).panel::<SvnPanel>(cx).is_none());
        assert!(cx.global::<Registry>().repositories.is_empty());
        assert!(cx.global::<Registry>().test_requests.is_empty());
    });
    Ok(())
}

#[gpui::test]
async fn suggested_checkout_folders_follow_url_until_edited(cx: &mut TestAppContext) {
    let result = exercise_suggestions(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_suggestions(cx: &mut TestAppContext) -> Result<()> {
    init_test(cx);
    let directory = tempfile::tempdir()?;
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(directory.path(), json!({})).await;
    let project = Project::test(fs, [directory.path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project, window, cx)
    });
    cx.run_until_parked();
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    let answers = workspace.update_in(cx, |workspace, window, cx| {
        dialog::Form::new("SVN Checkout", "Check Out")
            .field("Repository URL", "https://example.test/trunk")
            .field(dialog::DESTINATION, r"C:\work")
            .show(workspace, window, cx)
    });
    cx.run_until_parked();
    let (url, destination) = workspace
        .read_with(cx, |workspace, cx| {
            let dialog = workspace.active_modal::<dialog::Dialog>(cx)?;
            Some((
                dialog.read(cx).editor("Repository URL")?,
                dialog.read(cx).editor(dialog::DESTINATION)?,
            ))
        })
        .context("Missing checkout form")?;
    assert_eq!(
        destination.read_with(cx, |editor, cx| editor.text(cx)),
        r"C:\work\trunk"
    );
    url.update_in(cx, |editor, window, cx| {
        editor.set_text("https://example.test/branches/work%20A", window, cx)
    });
    cx.run_until_parked();
    assert_eq!(
        destination.read_with(cx, |editor, cx| editor.text(cx)),
        r"C:\work\work A"
    );
    destination.update_in(cx, |editor, window, cx| {
        editor.set_text(r"C:\custom", window, cx)
    });
    url.update_in(cx, |editor, window, cx| {
        editor.set_text("https://example.test/other", window, cx)
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-enter");
    cx.run_until_parked();
    assert_eq!(answers.await?.text(dialog::DESTINATION), r"C:\custom");
    Ok(())
}

#[gpui::test]
async fn global_ignores_without_a_working_copy(cx: &mut TestAppContext) {
    let result = exercise_global_ignores(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_global_ignores(cx: &mut TestAppContext) -> Result<()> {
    init_test(cx);
    let directory = tempfile::tempdir()?;
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(directory.path(), json!({"example.txt":"hello"}))
        .await;
    let project = Project::test(fs, [directory.path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project, window, cx)
    });
    cx.run_until_parked();
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    cx.dispatch_action(EditGlobalIgnores);
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.active_modal::<dialog::Dialog>(cx).is_some());
    });
    cx.simulate_keystrokes("ctrl-enter");
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.active_modal::<dialog::Dialog>(cx).is_none());
        let last = cx
            .global::<Registry>()
            .test_requests
            .last()
            .context("Missing save request")?;
        let Operation::WriteGlobalIgnores {
            patterns: Some(patterns),
            ..
        } = &last.operation
        else {
            anyhow::bail!("Expected changed patterns")
        };
        assert_eq!(patterns.matches('\n').count(), 2);
        anyhow::Ok(())
    })?;
    for patterns in [Some("*.bak\n生成物"), Some(""), None, Some("*.bak\n*.tmp")] {
        cx.dispatch_action(EditGlobalIgnores);
        cx.run_until_parked();
        let form = workspace
            .read_with(cx, |workspace, cx| {
                assert!(workspace.panel::<SvnPanel>(cx).is_none());
                workspace.active_modal::<dialog::Dialog>(cx)
            })
            .context("Missing global ignores dialog")?;
        let initial = form.update_in(cx, |form, window, cx| {
            form.edit_patterns(patterns, window, cx)
        })?;
        assert_eq!(initial, "*.bak\n*.tmp");
        cx.run_until_parked();
        cx.update(|_, cx| {
            let registry = cx.global::<Registry>();
            assert!(registry.writes.is_empty());
            let last = registry
                .test_requests
                .last()
                .context("Missing config request")?;
            if patterns == Some(&initial) {
                assert!(matches!(last.operation, Operation::ReadGlobalIgnores));
            } else {
                let Operation::WriteGlobalIgnores {
                    fingerprint,
                    patterns: sent,
                } = &last.operation
                else {
                    anyhow::bail!("Missing save request");
                };
                assert_eq!(fingerprint, "original");
                assert_eq!(sent.as_deref(), patterns);
            }
            anyhow::Ok(())
        })?;
    }
    Ok(())
}

#[gpui::test]
async fn detection_waits_for_project_trust(cx: &mut TestAppContext) {
    let result = exercise_project_trust(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_project_trust(cx: &mut TestAppContext) -> Result<()> {
    use project::trusted_worktrees::PathTrust;

    init_test(cx);
    cx.update(|cx| {
        let mut settings = ProjectSettings::get_global(cx).clone();
        settings.session.trust_all_worktrees = false;
        ProjectSettings::override_global(settings, cx);
    });
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("restricted");
    create_wc(&root)?;
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(&root, json!({"changed.txt":"test"})).await;
    let project = Project::test(fs, [root.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project.clone(), window, cx)
    });
    cx.run_until_parked();
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    cx.update(|_, cx| {
        assert!(workspace.read(cx).panel::<SvnPanel>(cx).is_none());
        assert!(cx.global::<Registry>().test_requests.is_empty());
        let store = project.read(cx).worktree_store();
        let id = project
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .context("Missing worktree")?
            .read(cx)
            .id();
        let trust = TrustedWorktrees::try_get_global(cx).context("Missing trust store")?;
        trust.update(cx, |trust, cx| {
            trust.trust(&store, [PathTrust::Worktree(id)].into_iter().collect(), cx);
        });
        anyhow::Ok(())
    })?;
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.panel::<SvnPanel>(cx).is_some());
        assert!(
            cx.global::<Registry>()
                .test_requests
                .iter()
                .all(|request| !request.operation.uses_network())
        );
    });
    let browser = workspace
        .read_with(cx, |workspace, cx| {
            workspace.panel::<SvnPanel>(cx)?.read(cx).current_browser()
        })
        .context("Missing trusted browser")?;
    cx.update(|_, cx| {
        let store = project.read(cx).worktree_store();
        let id = project
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .context("Missing worktree")?
            .read(cx)
            .id();
        let trust = TrustedWorktrees::try_get_global(cx).context("Missing trust store")?;
        trust.update(cx, |trust, cx| {
            trust.clear_trusted_paths();
            trust.restrict(
                store.downgrade(),
                [PathTrust::Worktree(id)].into_iter().collect(),
                cx,
            );
        });
        anyhow::Ok(())
    })?;
    cx.run_until_parked();
    assert!(!browser.read_with(cx, |browser, _| browser.active));
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.panel::<SvnPanel>(cx).is_none());
    });
    Ok(())
}

#[gpui::test]
async fn restrict_parent_until_every_sibling_and_parent_are_trusted(cx: &mut TestAppContext) {
    let result = exercise_subfolder_trust(cx, true).await;
    assert!(result.is_ok(), "{result:?}");
}

#[gpui::test]
async fn temporary_parent_permission_expires_on_restart(cx: &mut TestAppContext) {
    let result = exercise_subfolder_trust(cx, false).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_subfolder_trust(cx: &mut TestAppContext, remember: bool) -> Result<()> {
    use project::trusted_worktrees::PathTrust;
    init_test(cx);
    cx.update(|cx| {
        let mut settings = ProjectSettings::get_global(cx).clone();
        settings.session.trust_all_worktrees = false;
        ProjectSettings::override_global(settings, cx);
    });
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("parent");
    create_wc(&root)?;
    let first = root.join("a");
    let second = root.join("b");
    std::fs::create_dir(&first)?;
    std::fs::create_dir(&second)?;
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(&root, json!({"a":{},"b":{}})).await;
    let project = Project::test(fs, [first.as_path(), second.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project.clone(), window, cx)
    });
    cx.run_until_parked();
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    let ids = project.read_with(cx, |project, cx| {
        project
            .visible_worktrees(cx)
            .map(|tree| tree.read(cx).id())
            .collect::<Vec<_>>()
    });
    assert_eq!(ids.len(), 2);
    for (index, id) in ids.into_iter().enumerate() {
        cx.update(|_, cx| {
            let store = project.read(cx).worktree_store();
            let trust = TrustedWorktrees::try_get_global(cx).context("Missing trust store")?;
            trust.update(cx, |trust, cx| {
                trust.trust(&store, [PathTrust::Worktree(id)].into_iter().collect(), cx);
            });
            anyhow::Ok(())
        })?;
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let panel = workspace.panel::<SvnPanel>(cx);
            assert_eq!(panel.is_some(), index == 1);
            assert!(panel.is_none_or(|panel| panel.read(cx).current_browser().is_none()));
            assert!(cx.global::<Registry>().test_requests.is_empty());
        });
    }
    cx.dispatch_action(DetectWorkingCopy);
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer(if remember {
        "Remember for This Workspace"
    } else {
        "Enable for This Workspace"
    });
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert!(
            workspace
                .panel::<SvnPanel>(cx)
                .is_some_and(|panel| panel.read(cx).current_browser().is_some())
        );
        assert!(
            cx.global::<Registry>()
                .test_requests
                .iter()
                .all(|request| request.root == root)
        );
    });
    let app_state = workspace.read_with(cx, |workspace, _| workspace.app_state().clone());
    let reopened = cx.update(|window, cx| {
        cx.new(|cx| Workspace::new(None, project.clone(), app_state.clone(), window, cx))
    });
    cx.run_until_parked();
    reopened.read_with(cx, |workspace, cx| {
        assert_eq!(
            workspace
                .panel::<SvnPanel>(cx)
                .is_some_and(|panel| panel.read(cx).current_browser().is_some()),
            remember
        );
    });
    assert!(!cx.has_pending_prompt());
    if !remember {
        return Ok(());
    }
    cx.dispatch_action(ForgetWorkingCopies);
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert!(
            workspace
                .panel::<SvnPanel>(cx)
                .is_some_and(|panel| panel.read(cx).current_browser().is_none())
        );
    });
    let forgotten = cx.update(|window, cx| {
        cx.new(|cx| Workspace::new(None, project.clone(), app_state.clone(), window, cx))
    });
    cx.run_until_parked();
    forgotten.read_with(cx, |workspace, cx| {
        assert!(
            workspace
                .panel::<SvnPanel>(cx)
                .is_some_and(|panel| panel.read(cx).current_browser().is_none())
        );
    });
    Ok(())
}

#[gpui::test]
async fn visible_panel_checks_for_incoming_revisions(cx: &mut TestAppContext) {
    let result = exercise_incoming(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_incoming(cx: &mut TestAppContext) -> Result<()> {
    init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("incoming");
    create_wc(&root)?;
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(&root, json!({})).await;
    let project = Project::test(fs, [root.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project, window, cx)
    });
    cx.run_until_parked();
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    let browser = workspace
        .read_with(cx, |workspace, cx| {
            workspace.panel::<SvnPanel>(cx)?.read(cx).current_browser()
        })
        .context("Missing browser")?;
    let advance = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));
        cx.run_until_parked();
    };
    let incoming = |cx: &mut VisualTestContext| {
        browser.read_with(cx, |browser, cx| {
            browser.repository.read(cx).snapshot.incoming
        })
    };
    advance(cx);
    assert!(!incoming(cx));
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.open_panel::<SvnPanel>(window, cx)
    });
    advance(cx);
    assert!(incoming(cx));
    browser.update_in(cx, |browser, window, cx| browser.refresh(false, window, cx));
    cx.run_until_parked();
    assert!(incoming(cx));
    browser.update_in(cx, |browser, window, cx| {
        browser
            .repository
            .update(cx, |repo, _| repo.snapshot.incoming = false);
        browser.refresh_page(window, cx);
    });
    cx.run_until_parked();
    assert!(incoming(cx));
    let expire_check = |cx: &mut VisualTestContext| {
        browser.update(cx, |browser, cx| {
            browser.repository.update(cx, |repo, _| {
                repo.last_remote = None;
                repo.snapshot.checked_millis = None;
                repo.snapshot.incoming = false;
            });
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(301));
        cx.run_until_parked();
    };
    expire_check(cx);
    assert!(incoming(cx));
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.close_panel::<SvnPanel>(window, cx)
    });
    cx.run_until_parked();
    expire_check(cx);
    assert!(!incoming(cx));
    browser.update(cx, |browser, cx| {
        browser.repository.update(cx, |repo, _| {
            repo.last_remote = Some(svn::now_millis());
            repo.snapshot.checked_millis = Some(0);
        });
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.open_panel::<SvnPanel>(window, cx)
    });
    cx.run_until_parked();
    assert!(incoming(cx));
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.close_panel::<SvnPanel>(window, cx)
    });
    cx.run_until_parked();
    expire_check(cx);
    browser.update(cx, |browser, _| {
        browser.settings.auto_check_incoming = Some(false)
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.open_panel::<SvnPanel>(window, cx)
    });
    advance(cx);
    assert!(!incoming(cx));
    browser.update_in(cx, |browser, window, cx| browser.refresh_page(window, cx));
    cx.run_until_parked();
    assert!(incoming(cx));
    Ok(())
}

#[gpui::test]
async fn discard_backup_warning_requires_explicit_confirmation(cx: &mut TestAppContext) {
    let result = exercise_discard_warning(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_discard_warning(cx: &mut TestAppContext) -> Result<()> {
    init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("discard");
    create_wc(&root)?;
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(&root, json!({"changed.txt":"edited"})).await;
    let project = Project::test(fs, [root.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project, window, cx)
    });
    cx.run_until_parked();
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    for (answer, expected) in [("Cancel", 0), ("Discard Without Backup", 1)] {
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.focus_panel::<SvnPanel>(window, cx)
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("down delete");
        cx.run_until_parked();
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        cx.simulate_prompt_answer(answer);
        cx.run_until_parked();
        cx.update(|_, cx| {
            let requests = &cx.global::<Registry>().test_requests;
            let retries = requests.iter().filter(|request| matches!(&request.operation,
                Operation::DiscardWithoutBackup { unlock: false, fingerprint } if fingerprint == "reviewed"
            )).collect::<Vec<_>>();
            assert_eq!(retries.len(), expected);
            for retry in retries {
                assert_eq!(retry.selection.len(), 1);
                assert_eq!(retry.selection.first().map(|entry| entry.path.clone()), Some(root.join("changed.txt")));
            }
        });
    }
    Ok(())
}

#[gpui::test]
async fn stash_and_discard_review_paths_and_locks(cx: &mut TestAppContext) {
    let result = exercise_stash_review(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_stash_review(cx: &mut TestAppContext) -> Result<()> {
    init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("stash-review");
    create_wc(&root)?;
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(&root, json!({"changed.txt": "edited"}))
        .await;
    let project = Project::test(fs, [root.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project, window, cx)
    });
    cx.run_until_parked();
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_panel::<SvnPanel>(window, cx)
    });
    cx.run_until_parked();
    let browser = workspace
        .read_with(cx, |workspace, cx| {
            workspace.panel::<SvnPanel>(cx)?.read(cx).current_browser()
        })
        .context("Missing browser")?;
    let changed = Entry {
        path: root.join("changed.txt"),
        state: State::Modified,
        versioned: true,
        local_lock: Some(svn::Lock {
            token: "token".into(),
            owner: "owner".into(),
            comment: "Working".into(),
            created_micros: 1,
        }),
        ..Default::default()
    };
    let child = root.join("problem/child.txt");
    browser.update_in(cx, |browser, window, cx| {
        browser.commit.update(cx, |editor, cx| {
            editor.set_text("Draft to keep", window, cx)
        });
        browser.repository.update(cx, |repository, _| {
            repository.snapshot.entries = vec![
                changed.clone(),
                Entry {
                    path: root.join("problem"),
                    directory: true,
                    versioned: true,
                    state: State::Conflicted,
                    conflict: Some(svn::ConflictKind::Tree),
                    ..Default::default()
                },
                Entry {
                    path: child.clone(),
                    versioned: true,
                    state: State::Modified,
                    ..Default::default()
                },
            ];
        });
        browser.checked = BTreeSet::from([changed.path.clone(), child.clone()]);
        browser.command(commands::Command::Stash, None, window, cx);
    });
    cx.run_until_parked();
    let form = workspace
        .read_with(cx, |workspace, cx| {
            workspace.active_modal::<dialog::Dialog>(cx)
        })
        .context("Missing stash review")?;
    form.read_with(cx, |form, cx| {
        let editor = form.editor("Message").context("Missing stash message")?;
        assert_eq!(editor.read(cx).text(cx), "Draft to keep");
        assert!(form.details().contains("Excluded 1"));
        assert!(form.details().contains("child.txt"));
        anyhow::Ok(())
    })?;
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    browser.update_in(cx, |browser, window, cx| {
        assert_eq!(browser.commit.read(cx).text(cx), "Draft to keep");
        assert!(cx.global::<Registry>().test_requests.iter().any(|request| {
            matches!(&request.operation, Operation::Stash(svn::StashAction::Create { message, unlock: false })
                if message == "Draft to keep" && request.selection == [changed.clone()])
        }));
        browser.repository.update(cx, |repository, _| {
            repository.snapshot.entries = vec![changed.clone()];
        });
        browser.checked = BTreeSet::from([changed.path.clone()]);
        browser.command(commands::Command::Discard, None, window, cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Discard Without Backup");
    cx.run_until_parked();
    cx.update(|_, cx| {
        let requests = &cx.global::<Registry>().test_requests;
        assert!(
            requests
                .iter()
                .any(|request| matches!(&request.operation, Operation::Revert { unlock: true }))
        );
        assert!(requests.iter().any(|request| matches!(
            &request.operation,
            Operation::DiscardWithoutBackup { unlock: true, .. }
        )));
    });
    Ok(())
}

#[gpui::test]
async fn changing_svn_dock_moves_the_visible_panel(cx: &mut TestAppContext) {
    let result = exercise_dock_setting(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_dock_setting(cx: &mut TestAppContext) -> Result<()> {
    use gpui::UpdateGlobal as _;
    use workspace::dock::DockPosition;
    init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("dock");
    create_wc(&root)?;
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(&root, json!({})).await;
    let project = Project::test(fs, [root.as_path()], cx).await;
    let (multi, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    cx.run_until_parked();
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    let panel = workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_panel::<SvnPanel>(window, cx);
            workspace.left_dock().read(cx).panel::<SvnPanel>()
        })
        .context("Default SVN dock")?;
    for (side, expected) in [
        (Some("right"), DockPosition::Right),
        (Some("left"), DockPosition::Left),
        (Some("right"), DockPosition::Right),
        (None, DockPosition::Left),
    ] {
        let mut settings = json!({"session": {"trust_all_worktrees": true}});
        if let Some(side) = side {
            settings["svn"] = json!({"dock": side});
        }
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(&settings.to_string(), cx).result()
            })
        })?;
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let dock = workspace.dock_at_position(expected).read(cx);
            assert_eq!(SvnSettings::get_global(cx).dock, expected, "{settings}");
            assert!(dock.panel::<SvnPanel>().is_some(), "{settings}");
            assert!(dock.is_open(), "{settings}");
            assert_eq!(
                dock.visible_panel().map(|item| item.panel_id()),
                Some(panel.entity_id())
            );
            assert_eq!(
                workspace
                    .all_docks()
                    .iter()
                    .filter(|dock| dock.read(cx).panel::<SvnPanel>().is_some())
                    .count(),
                1
            );
        });
    }
    Ok(())
}

#[gpui::test]
async fn restart_restores_nested_copy_and_late_panel(cx: &mut TestAppContext) {
    let result = exercise_restart(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_restart(cx: &mut TestAppContext) -> Result<()> {
    use workspace::dock::Panel as _;
    init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("main");
    let nested = root.join("nested");
    create_wc(&root)?;
    create_wc(&nested)?;
    let file = nested.join("changed.txt");
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(&root, json!({"nested":{"changed.txt":"text"}}))
        .await;
    let project = Project::test(fs, [root.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project.clone(), window, cx)
    });
    cx.run_until_parked();
    let first = multi.read_with(cx, |multi, _| multi.workspace().clone());
    first
        .update_in(cx, |workspace, window, cx| {
            assert!(!workspace.left_dock().read(cx).is_open());
            let panel = workspace.panel::<SvnPanel>(cx).context("Automatic panel")?;
            assert!(panel.read(cx).icon(window, cx).is_some());
            Ok::<_, anyhow::Error>(workspace.open_abs_path(file, Default::default(), window, cx))
        })?
        .await?;
    cx.run_until_parked();
    cx.dispatch_action(DetectWorkingCopy);
    cx.run_until_parked();
    let selected = |workspace: &Workspace, cx: &App| {
        let browser = workspace
            .panel::<SvnPanel>(cx)?
            .read(cx)
            .current_browser()?;
        Some(browser.read(cx).root.path.clone())
    };
    let layout = first.update_in(cx, |workspace, window, cx| {
        assert_eq!(selected(workspace, cx), Some(nested.clone()));
        workspace.capture_dock_state(window, cx)
    });
    assert!(layout.left.visible);
    let app_state = first.read_with(cx, |workspace, _| workspace.app_state().clone());
    let restored = cx.update(|window, cx| {
        cx.new(|cx| Workspace::new(None, project.clone(), app_state.clone(), window, cx))
    });
    restored.update_in(cx, |workspace, window, cx| {
        assert!(workspace.panel::<SvnPanel>(cx).is_none());
        workspace.set_dock_structure(layout.clone(), window, cx);
        workspace.finish_dock_restoration(cx);
    });
    cx.run_until_parked();
    let closed = restored.update_in(cx, |workspace, window, cx| {
        assert_eq!(selected(workspace, cx), Some(nested.clone()));
        assert_eq!(
            workspace
                .left_dock()
                .read(cx)
                .visible_panel()
                .map(|panel| panel.persistent_name()),
            Some("SvnPanel")
        );
        workspace.close_panel::<SvnPanel>(window, cx);
        workspace.capture_dock_state(window, cx)
    });
    assert!(!closed.left.visible);
    let switched = cx.update(|window, cx| {
        cx.new(|cx| Workspace::new(None, project.clone(), app_state.clone(), window, cx))
    });
    switched.update_in(cx, |workspace, window, cx| {
        use workspace::dock::{DockPosition, test::TestPanel};
        assert!(workspace.panel::<SvnPanel>(cx).is_none());
        workspace.finish_dock_restoration(cx);
        workspace.set_dock_structure(layout, window, cx);
        let panel = cx.new(|cx| TestPanel::new(DockPosition::Left, 100, cx));
        workspace.add_panel(panel, window, cx);
        workspace.open_panel::<TestPanel>(window, cx);
    });
    cx.run_until_parked();
    switched.read_with(cx, |workspace, cx| {
        assert!(workspace.panel::<SvnPanel>(cx).is_some());
        assert_eq!(
            workspace
                .left_dock()
                .read(cx)
                .visible_panel()
                .map(|panel| panel.persistent_name()),
            Some(workspace::dock::test::TestPanel::persistent_name())
        );
    });
    std::fs::rename(nested.join(".svn"), nested.join("removed"))?;
    let reopened = cx.update(|window, cx| {
        cx.new(|cx| Workspace::new(None, project.clone(), app_state.clone(), window, cx))
    });
    reopened.update_in(cx, |workspace, window, cx| {
        assert!(workspace.panel::<SvnPanel>(cx).is_none());
        workspace.finish_dock_restoration(cx);
        workspace.set_dock_structure(closed, window, cx);
    });
    cx.run_until_parked();
    reopened.read_with(cx, |workspace, cx| {
        assert_eq!(selected(workspace, cx), Some(root.clone()));
        assert!(!workspace.left_dock().read(cx).is_open());
        assert!(
            cx.global::<Registry>()
                .test_requests
                .iter()
                .all(|request| !request.operation.uses_network())
        );
    });
    Ok(())
}

#[gpui::test]
async fn mixed_project_pauses_when_editing_an_ordinary_file(cx: &mut TestAppContext) {
    let result = exercise_activity(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_activity(cx: &mut TestAppContext) -> Result<()> {
    init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("wc");
    let plain = directory.path().join("plain");
    create_wc(&root)?;
    std::fs::create_dir(&plain)?;
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(&root, json!({"changed.txt":"working"}))
        .await;
    fs.insert_tree(&plain, json!({"file.txt":"plain"})).await;
    let project = Project::test(fs, [root.as_path(), plain.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project, window, cx)
    });
    cx.run_until_parked();
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    let browser = workspace
        .read_with(cx, |workspace, cx| {
            workspace.panel::<SvnPanel>(cx)?.read(cx).current_browser()
        })
        .context("Missing browser")?;
    for (path, expected) in [
        (plain.join("file.txt"), false),
        (root.join("changed.txt"), true),
    ] {
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_abs_path(path, Default::default(), window, cx)
            })
            .await?;
        cx.run_until_parked();
        let count = browser.read_with(cx, |browser, cx| {
            assert_eq!(browser.active, expected);
            cx.global::<Registry>().test_requests.len()
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(5));
        cx.run_until_parked();
        if !expected {
            browser.read_with(cx, |_, cx| {
                assert_eq!(cx.global::<Registry>().test_requests.len(), count)
            });
            let panel = workspace
                .read_with(cx, |workspace, cx| workspace.panel::<SvnPanel>(cx))
                .context("Missing mixed project panel")?;
            browser.update(cx, |browser, _| {
                browser.settings.auto_check_locks = true;
                browser.settings.interval = 30;
            });
            panel.update_in(cx, |panel, window, cx| {
                assert_eq!(
                    panel.for_command(Some(&root), window, cx),
                    Some(browser.clone())
                );
            });
            cx.run_until_parked();
            let requested = browser.read_with(cx, |browser, cx| {
                assert!(!browser.monitoring());
                let requests = &cx.global::<Registry>().test_requests;
                assert_eq!(requests.len(), count + 1);
                assert!(
                    requests
                        .iter()
                        .all(|request| !request.operation.uses_network())
                );
                requests.len()
            });
            cx.executor()
                .advance_clock(std::time::Duration::from_secs(120));
            cx.run_until_parked();
            browser.update(cx, |browser, cx| {
                assert_eq!(cx.global::<Registry>().test_requests.len(), requested);
                browser.settings.auto_check_locks = false;
            });
        }
    }
    Ok(())
}

#[gpui::test]
async fn independent_workspace_selections_share_the_same_copy(cx: &mut TestAppContext) {
    let result = verify_multi_workspace(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn verify_multi_workspace(cx: &mut TestAppContext) -> Result<()> {
    init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("project");
    let nested = root.join("nested");
    std::fs::create_dir_all(&nested)?;
    create_wc(&root)?;
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(&root, json!({"nested":{},"changed.txt":"abc"}))
        .await;
    let project = Project::test(fs.clone(), [root.as_path()], cx).await;
    let second = Project::test(fs, [nested.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project, window, cx)
    });
    cx.run_until_parked();
    let first = multi.read_with(cx, |multi, _| multi.workspace().clone());
    let current = |workspace: &Entity<Workspace>, cx: &mut VisualTestContext| {
        workspace.read_with(cx, |workspace, cx| {
            workspace.panel::<SvnPanel>(cx)?.read(cx).current_browser()
        })
    };
    let first_browser = current(&first, cx).context("First SVN panel")?;
    first_browser.update_in(cx, |browser, window, cx| {
        browser.set_active(true, window, cx);
        browser.refresh(false, window, cx);
    });
    cx.run_until_parked();
    first_browser.update(cx, |browser, cx| {
        browser.select_all(false, cx);
        assert_eq!(browser.checked.len(), 1);
    });
    let job = std::sync::Arc::new(svn::Job::interactive_transfer());
    let transfer = first
        .update_in(cx, |workspace, window, cx| {
            dialog::TransferProgress::show(
                workspace,
                job.clone(),
                dialog::Transfer::Checkout,
                "test".into(),
                window,
                cx,
            )
        })
        .context("Missing checkout progress")?;
    cx.run_until_parked();
    let progress = first
        .read_with(cx, |workspace, cx| {
            workspace.active_modal::<dialog::TransferProgress>(cx)
        })
        .context("Missing checkout modal")?;
    let second = multi.update_in(cx, |multi, window, cx| {
        multi.test_add_workspace(second, window, cx)
    });
    cx.run_until_parked();
    let second_browser = current(&second, cx).context("Second SVN panel")?;
    let challenge = |cx: &mut VisualTestContext| {
        progress.update_in(cx, |progress, window, cx| {
            progress.refresh(
                &first,
                Some(svn::AuthChallenge {
                    realm: "test repository".into(),
                    username: "test".into(),
                    attempt: 1,
                }),
                window,
                cx,
            );
            progress.has_sign_in()
        })
    };
    assert!(!challenge(cx));
    cx.update(|_, cx| {
        let a = first_browser.read(cx);
        let b = second_browser.read(cx);
        assert_eq!(a.repository, b.repository);
        assert_ne!(a.drafts_path, b.drafts_path);
        assert!(!a.active);
        assert_eq!(a.checked.len(), 1);
        assert!(b.checked.is_empty());
        assert!(!b.tree.rows.is_empty());
        assert!(
            cx.global::<Registry>()
                .test_requests
                .iter()
                .all(|request| !request.operation.uses_network())
        );
    });
    multi.update_in(cx, |multi, window, cx| {
        multi.activate(first.clone(), None, window, cx)
    });
    cx.run_until_parked();
    assert!(challenge(cx));
    cx.run_until_parked();
    let password_focused = |cx: &mut VisualTestContext| {
        cx.update(|window, cx| progress.read(cx).password_focused(window, cx))
    };
    assert!(password_focused(cx));
    multi.update_in(cx, |multi, window, cx| {
        multi.activate(second.clone(), None, window, cx)
    });
    cx.run_until_parked();
    assert!(!password_focused(cx));
    multi.update_in(cx, |multi, window, cx| {
        multi.activate(first.clone(), None, window, cx)
    });
    cx.run_until_parked();
    assert!(password_focused(cx));
    job.cancel()?;
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(300));
    cx.run_until_parked();
    assert!(!progress.read_with(cx, |progress, _| progress.has_sign_in()));
    cx.update(|_, cx| transfer.finish(cx));
    cx.run_until_parked();
    first_browser.update_in(cx, |browser, window, cx| {
        browser.change_page(Page::Log, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        first_browser.read_with(cx, |browser, _| browser.page),
        Page::Log
    );
    Ok(())
}

#[gpui::test]
async fn external_update_keeps_credentials_scoped(cx: &mut TestAppContext) {
    let result = exercise_external_update(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_external_update(cx: &mut TestAppContext) -> Result<()> {
    init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("external-update");
    create_wc(&root)?;
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(&root, json!({"changed.txt":"abc"})).await;
    let project = Project::test(fs, [root.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project, window, cx)
    });
    cx.run_until_parked();
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    let browser = workspace
        .read_with(cx, |workspace, cx| {
            workspace.panel::<SvnPanel>(cx)?.read(cx).current_browser()
        })
        .context("Missing SVN panel")?;
    browser.update_in(cx, |browser, window, cx| {
        browser.set_active(true, window, cx);
        browser.refresh(false, window, cx);
    });
    cx.run_until_parked();
    browser.update(cx, |browser, cx| {
        browser.credentials = Some((
            browser
                .repository
                .read(cx)
                .identity()
                .context("Missing repository")?,
            svn::Credentials {
                username: "user".into(),
                password: "test".into(),
            },
        ));
        anyhow::Ok(())
    })?;
    for include_externals in [true, false] {
        browser.update_in(cx, |browser, window, cx| {
            browser.run(
                Operation::Update {
                    revision: svn::Revision::Head,
                    include_externals,
                    approved: None,
                },
                vec![],
                window,
                cx,
            );
            assert_eq!(
                workspace
                    .read(cx)
                    .active_modal::<dialog::TransferProgress>(cx)
                    .is_some(),
                include_externals
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(
                workspace
                    .active_modal::<dialog::TransferProgress>(cx)
                    .is_none()
            );
            let request = cx
                .global::<Registry>()
                .test_requests
                .iter()
                .rev()
                .find(|request| matches!(request.operation, Operation::Update { .. }))
                .context("Missing update")?;
            assert_eq!(request.credentials.is_none(), include_externals);
            anyhow::Ok(())
        })?;
    }
    let job = std::sync::Arc::new(svn::Job::interactive_transfer());
    let transfer = workspace
        .update_in(cx, |workspace, window, cx| {
            dialog::TransferProgress::show(
                workspace,
                job.clone(),
                dialog::Transfer::Update,
                "first".into(),
                window,
                cx,
            )
        })
        .context("Missing update progress")?;
    cx.run_until_parked();
    job.cancel()?;
    workspace.update_in(cx, |workspace, window, cx| {
        assert!(workspace.hide_modal(window, cx));
        remove_panel(workspace, window, cx);
        assert!(
            dialog::TransferProgress::show(
                workspace,
                std::sync::Arc::new(svn::Job::interactive_transfer()),
                dialog::Transfer::Checkout,
                "second".into(),
                window,
                cx,
            )
            .is_none()
        );
    });
    cx.run_until_parked();
    cx.dispatch_action(Cancel);
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Keep Waiting");
    cx.update(|_, cx| transfer.finish(cx));
    assert!(cx.update(|_, cx| cx.global::<Registry>().transfers.is_empty()));
    Ok(())
}

#[test]
fn overlapping_operations_and_unwritten_checkout_targets_are_blocked() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let root = temporary.path().canonicalize()?;
    let child = root.join("nested");
    let mut registry = Registry::default();
    registry.reserve(&root, false)?;
    assert!(registry.reserve(&root, true).is_err());
    registry.reserve(&child, false)?;
    registry.release(&root);
    assert!(registry.reserve(&root, true).is_err());
    registry.release(&child);
    registry.reserve(&root, true)?;
    assert!(registry.reserve(&child, false).is_err());
    registry.release(&root);
    let unsaved = child.join("not-yet-created.txt");
    assert!(commands::checkout_destination(&child, &[unsaved]).is_err());
    assert!(commands::checkout_destination(&child, &[root.join("nested-other/file")]).is_ok());
    assert_eq!(
        commands::checkout_destination(&child, &[])?,
        svn::normalize(&child)
    );
    assert!(commands::checkout_destination(Path::new("relative"), &[]).is_err());
    std::fs::create_dir(&child)?;
    let config = root.join("config");
    std::fs::write(&config, "keep")?;
    assert!(commands::config_has_unsaved_edits(
        &config,
        &[child.join("../config")]
    )?);
    assert!(!commands::config_has_unsaved_edits(
        &config,
        &[child.join("config")]
    )?);
    Ok(())
}

#[test]
fn remembered_paths_require_the_same_workspace_and_checkout() -> Result<()> {
    use std::os::windows::fs::FileTimesExt as _;
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("parent");
    let project = root.join("project");
    let nested = project.join("nested");
    create_wc(&root)?;
    create_wc(&nested)?;
    let folder = Folder {
        id: project::WorktreeId::from_usize(1),
        directory: project,
        canonical: None,
        settings: SvnSettings::from_settings(&Default::default()),
    };
    let folders = vec![folder.clone()];
    let file = session::location(&folders, Some("first".into()));
    assert_ne!(file, session::location(&folders, Some("second".into())));
    let mut moved = folder.clone();
    moved.directory = root.join("other");
    assert_ne!(file, session::location(&[moved], Some("first".into())));
    let roots = detect(folders.clone(), vec![(folder.id, nested.clone())]);
    let identities = roots
        .iter()
        .filter_map(|root| session::identity(root).map(|id| (root.path.clone(), id)))
        .collect::<HashMap<_, _>>();
    let mut saved = session::Saved::default();
    saved.update_roots(&roots, &identities);
    let approval = &identities.get(&root).context("No parent")?.approval;
    saved.remember(&[(root.clone(), approval.clone())]);
    assert!(saved.approved(&root, approval));
    assert_eq!(
        saved.candidates(&folders),
        vec![(folder.id, nested.clone())]
    );
    for path in [&root, &nested] {
        let file = std::fs::File::options()
            .write(true)
            .open(path.join(".svn/wc.db"))?;
        file.set_times(std::fs::FileTimes::new().set_created(std::time::UNIX_EPOCH))?;
    }
    assert!(saved.candidates(&folders).is_empty());
    let parent = roots
        .iter()
        .find(|item| item.path == root)
        .context("Missing parent")?;
    let replacement = session::identity(parent).context("Missing replacement")?;
    assert!(!saved.approved(&root, &replacement.approval));
    Ok(())
}

#[test]
fn discovery_groups_nested_projects_and_explicit_roots() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("main");
    let sub = root.join("src");
    let nested = sub.join("nested");
    let other = directory.path().join("other");
    for folder in [&root, &nested, &other] {
        create_wc(folder)?;
    }
    let folders = [&root, &sub, &other]
        .into_iter()
        .enumerate()
        .map(|(index, path)| Folder {
            id: project::WorktreeId::from_usize(index + 1),
            directory: path.clone(),
            canonical: None,
            settings: SvnSettings::from_settings(&Default::default()),
        })
        .collect::<Vec<_>>();
    let roots = detect(folders.clone(), Vec::new());
    assert_eq!(roots.len(), 2);
    let first = roots.first().context("Missing WC")?;
    assert_eq!(first.folders.len(), 2);
    assert!(first.contains_file(project::WorktreeId::from_usize(2), &sub.join("x")));
    assert!(!first.contains_file(project::WorktreeId::from_usize(3), &sub.join("x")));
    assert_eq!(first.map(&sub.join("x")), Some(sub.join("x")));
    assert_eq!(
        detect(folders, vec![(project::WorktreeId::from_usize(2), nested)]).len(),
        3
    );
    Ok(())
}

#[test]
fn filtered_ranges_and_folders_stay_in_scope() -> Result<()> {
    let root = Path::new(r"C:\work");
    let files = [
        "a/foo.txt",
        "b/foo.txt",
        "b/hidden.txt",
        "b/outside/foo.txt",
    ]
    .map(|path| Entry {
        path: root.join(path),
        state: State::Modified,
        versioned: true,
        ..Default::default()
    });
    let mut tree = Tree::default();
    tree.changes(
        root,
        &files,
        "foo",
        &BTreeSet::new(),
        false,
        &[root.join("a"), root.join("b/foo.txt")],
        true,
    );
    tree.mark(&root.join("a/foo.txt"), false, false);
    tree.mark(&root.join("b/foo.txt"), false, true);
    let last = tree.rows.last().context("Missing last row")?.clone();
    let target = tree.for_action(last, Page::Changes);
    assert_eq!(
        target.action_paths(),
        vec![
            root.join("a/foo.txt"),
            root.join("b"),
            root.join("b/foo.txt")
        ]
    );
    let files = [root.join("a/foo.txt"), root.join("b/foo.txt")];
    assert_eq!(
        target.visible_changes.as_deref(),
        Some(&BTreeSet::from(files.clone()))
    );
    assert_eq!(target.visible_lock_files.as_deref(), Some(files.as_slice()));
    tree.marked.clear();
    let folder = tree
        .rows
        .iter()
        .find(|row| row.path.as_deref() == Some(&root.join("b")))
        .context("Missing folder")?
        .clone();
    let target = tree.for_action(folder, Page::Changes);
    assert_eq!(
        target.visible_lock_files.as_deref(),
        Some([root.join("b/foo.txt")].as_slice())
    );
    assert_eq!(
        target.visible_changes.as_deref(),
        Some(&BTreeSet::from([root.join("b/foo.txt")]))
    );
    Ok(())
}

#[test]
fn filter_scope_and_partial_selection() {
    let root = Path::new(r"C:\work");
    let files = ["code/a.rs", "code/b.rs", "assets/picture.jpg"].map(|name| Entry {
        path: root.join(name),
        state: State::Modified,
        versioned: true,
        ..Default::default()
    });
    let mut tree = Tree::default();
    tree.changes(
        root,
        &files,
        "",
        &BTreeSet::from([root.join("code/b.rs")]),
        true,
        &[root.join("code")],
        true,
    );
    assert_eq!(tree.rows.len(), 3);
    assert_eq!(tree.eligible.len(), 2);
    assert!(!tree.eligible.contains(&root.join("assets/picture.jpg")));
}

#[gpui::test]
async fn folder_preview_and_log_divider(cx: &mut TestAppContext) {
    let result = exercise_folder_preview(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_folder_preview(cx: &mut TestAppContext) -> Result<()> {
    use gpui::{Focusable as _, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, point, px};
    use std::time::Duration;
    init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("folder-preview");
    create_wc(&root)?;
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(&root, json!({"Game": {"src": {"file.rs": "changed"}}}))
        .await;
    let project = Project::test(fs, [root.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        let mut multi = MultiWorkspace::test_new(project.clone(), window, cx);
        multi.set_random_database_id(cx);
        multi
    });
    cx.run_until_parked();
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_panel::<SvnPanel>(window, cx)
    });
    cx.run_until_parked();
    let panel = workspace
        .read_with(cx, |workspace, cx| workspace.panel::<SvnPanel>(cx))
        .context("Missing panel")?;
    let browser = panel
        .read_with(cx, |panel, _| panel.current_browser())
        .context("Missing browser")?;
    let folder = root.join("Game");
    browser.update(cx, |browser, cx| {
        browser.settings.auto_check_incoming = Some(false);
        browser.repository.update(cx, |repo, _| {
            repo.snapshot.entries = vec![
                Entry {
                    path: folder.clone(),
                    directory: true,
                    versioned: true,
                    state: State::Modified,
                    properties: State::Modified,
                    ..Default::default()
                },
                Entry {
                    path: folder.join("src/file.rs"),
                    versioned: true,
                    state: State::Modified,
                    ..Default::default()
                },
            ];
        });
        browser.rebuild(cx);
        assert_eq!(browser.tree.rows.len(), 3);
    });
    cx.run_until_parked();
    let click = |selector: &'static str, cx: &mut VisualTestContext| -> Result<()> {
        let position = cx
            .debug_bounds(selector)
            .with_context(|| format!("Missing {selector}"))?
            .center();
        cx.simulate_click(position, Modifiers::default());
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        Ok(())
    };
    let requests = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            cx.global::<Registry>()
                .test_requests
                .iter()
                .filter(|request| matches!(request.operation, Operation::Diff { .. }))
                .count()
        })
    };
    click("svn-item-1", cx)?;
    assert_eq!(requests(cx), 0);
    browser.read_with(cx, |browser, _| {
        assert_eq!(browser.tree.rows.len(), 3);
        assert_eq!(
            browser.selected.as_ref().and_then(|row| row.path.clone()),
            Some(folder.join("src"))
        );
    });
    let child = cx
        .debug_bounds("svn-item-2")
        .context("Missing child file")?
        .center();
    cx.simulate_click(child, Modifiers::default());
    cx.run_until_parked();
    click("svn-folder-toggle-0", cx)?;
    assert_eq!(
        browser.read_with(cx, |browser, _| browser.tree.rows.len()),
        1
    );
    click("svn-folder-toggle-0", cx)?;
    assert_eq!(requests(cx), 0);
    click("svn-item-0", cx)?;
    assert_eq!(requests(cx), 1);
    assert!(cx.debug_bounds("svn-property-changes").is_some());
    cx.update(|window, cx| {
        let state = browser.read(cx);
        assert!(panel.focus_handle(cx).is_focused(window));
        assert_eq!(state.tree.rows.len(), 3);
        assert_eq!(
            state.selected.as_ref().and_then(|row| row.path.as_ref()),
            Some(&folder)
        );
        let preview = workspace
            .read(cx)
            .active_pane()
            .read(cx)
            .preview_item()
            .and_then(|item| item.downcast::<diff::DiffView>())
            .context("Missing property preview")?;
        assert_eq!(
            preview.read(cx).location(cx).map(|(_, path)| path),
            Some(folder.clone())
        );
        anyhow::Ok(())
    })?;
    cx.simulate_keystrokes("left right");
    cx.run_until_parked();
    assert_eq!(
        browser.read_with(cx, |browser, _| browser.tree.rows.len()),
        3
    );
    assert_eq!(requests(cx), 1);
    browser.update_in(cx, |browser, window, cx| {
        browser.log = vec![svn::LogEntry {
            revision: 3,
            author: "Lee".into(),
            date: "2026-03-12".into(),
            message: "Update ignores".into(),
            paths: [("/Game", true), ("/Game/readme", false)]
                .map(|(path, directory)| svn::LogPath {
                    path: path.into(),
                    directory,
                    action: 'M',
                    copy_from: None,
                })
                .into(),
        }];
        browser.switch_page(Page::Log, true, window, cx);
    });
    cx.run_until_parked();
    click("svn-item-0", cx)?;
    assert_eq!(requests(cx), 2);
    cx.update(|_, cx| {
        assert!(cx.global::<Registry>().test_requests.iter().any(|request| matches!(
            &request.operation, Operation::Diff { comparison: svn::Comparison::Historical { path, revision: 3 }, .. } if path.directory
        )));
        assert_eq!(browser.read(cx).tree.detail_paths.len(), 2);
    });
    click("svn-folder-toggle-0", cx)?;
    assert_eq!(
        browser.read_with(cx, |browser, _| browser.tree.detail_paths.len()),
        1
    );
    assert_eq!(requests(cx), 2);
    let region = cx.debug_bounds("svn-log-split").context("Missing split")?;
    let divider = |cx: &mut VisualTestContext| {
        cx.debug_bounds("svn-log-divider")
            .context("Missing divider")
            .map(|bounds| bounds.center())
    };
    for target in [0.68, 0.32] {
        let start = divider(cx)?;
        let end = point(start.x, region.top() + region.size.height * target);
        cx.simulate_mouse_move(start, None, Modifiers::default());
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(
            start + point(px(0.), px(8.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        let actual = divider(cx)?;
        assert!(
            (actual.y - end.y).abs() < px(3.),
            "{start:?} -> {end:?}, got {actual:?}"
        );
    }
    cx.executor().advance_clock(Duration::from_millis(300));
    cx.run_until_parked();
    let (id, app_state) = workspace.read_with(cx, |workspace, _| {
        (workspace.database_id(), workspace.app_state().clone())
    });
    let id = id.context("Missing workspace ID")?;
    for (workspace_id, expected) in [(Some(id), 0.32), (None, 0.5)] {
        let restored = cx.update(|window, cx| {
            cx.new(|cx| {
                Workspace::new(workspace_id, project.clone(), app_state.clone(), window, cx)
            })
        });
        cx.run_until_parked();
        let split = restored
            .read_with(cx, |workspace, cx| {
                let panel = workspace.panel::<SvnPanel>(cx)?;
                let browser = panel.read(cx).current_browser()?;
                Some(browser.read(cx).log_split)
            })
            .context("Missing restored log split")?;
        assert!((split - expected).abs() < 0.03, "{workspace_id:?}: {split}");
    }

    let position = divider(cx)?;
    for click_count in [1, 2] {
        cx.simulate_event(MouseDownEvent {
            position,
            button: MouseButton::Left,
            click_count,
            ..Default::default()
        });
        cx.simulate_event(MouseUpEvent {
            position,
            button: MouseButton::Left,
            click_count,
            ..Default::default()
        });
        cx.run_until_parked();
    }
    assert!((divider(cx)?.y - region.center().y).abs() < px(1.));
    Ok(())
}

#[gpui::test]
async fn preview_follows_the_tree_until_pinned(cx: &mut TestAppContext) {
    let result = exercise_previews(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_previews(cx: &mut TestAppContext) -> Result<()> {
    use gpui::Focusable as _;
    use std::time::Duration;
    init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("preview");
    create_wc(&root)?;
    let source = "FIRST\nmiddle\nLAST\n";
    std::fs::write(root.join("other.txt"), source)?;
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(&root, json!({"changed.txt":"changed","other.txt":source}))
        .await;
    let project = Project::test(fs, [root.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project, window, cx)
    });
    cx.run_until_parked();
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_panel::<SvnPanel>(window, cx)
    });
    cx.run_until_parked();
    let panel = workspace
        .read_with(cx, |workspace, cx| workspace.panel::<SvnPanel>(cx))
        .context("Missing panel")?;
    let browser = panel
        .read_with(cx, |panel, _| panel.current_browser())
        .context("Missing browser")?;
    browser.update(cx, |browser, cx| {
        browser.repository.update(cx, |repository, _| {
            repository.snapshot.entries.push(Entry {
                path: root.join("other.txt"),
                versioned: true,
                state: State::Modified,
                ..Default::default()
            });
        });
        browser.rebuild(cx);
        assert_eq!(browser.tree.rows.len(), 2);
    });
    let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
    for (keys, expected, total) in [("down down up", "changed.txt", 1), ("down", "other.txt", 2)] {
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        cx.update(|window, cx| {
            let pane = pane.read(cx);
            assert!(panel.focus_handle(cx).is_focused(window));
            let preview = pane
                .preview_item()
                .and_then(|item| item.downcast::<diff::DiffView>())
                .context("Missing preview")?;
            assert!(
                preview
                    .read(cx)
                    .location(cx)
                    .context("Missing path")?
                    .1
                    .ends_with(expected)
            );
            assert_eq!(pane.items_of_type::<diff::DiffView>().count(), 1);
            assert_eq!(
                cx.global::<Registry>()
                    .test_requests
                    .iter()
                    .filter(|request| matches!(request.operation, Operation::Diff { .. }))
                    .count(),
                total
            );
            anyhow::Ok(())
        })?;
    }
    let previous = pane.read_with(cx, |pane, _| pane.preview_item_id());
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    pane.read_with(cx, |pane, _| {
        assert!(pane.preview_item_id().is_none());
        assert_eq!(pane.active_item().map(|item| item.item_id()), previous);
        assert_eq!(pane.items_of_type::<diff::DiffView>().count(), 1);
    });
    let comparison = workspace
        .read_with(cx, |workspace, cx| {
            workspace.active_item_as::<diff::DiffView>(cx)
        })
        .context("Pinned comparison")?;
    comparison.update_in(cx, |view, window, cx| {
        view.navigate_change(1, window, cx);
        view.jump_to_source(window, cx);
    });
    cx.run_until_parked();
    let editor = workspace
        .read_with(cx, |workspace, cx| {
            workspace.active_item_as::<editor::Editor>(cx)
        })
        .context("Source file editor")?;
    editor.update_in(cx, |editor, window, cx| {
        let snapshot = editor.snapshot(window, cx);
        assert_eq!(
            editor
                .selections
                .newest::<language::Point>(&snapshot)
                .head(),
            language::Point::new(2, 0)
        );
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_panel::<SvnPanel>(window, cx)
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("up shift-down ctrl-shift-c");
    cx.run_until_parked();
    let paths = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .context("Missing copied paths")?;
    assert_eq!(paths.lines().count(), 2);
    assert!(paths.contains("changed.txt") && paths.contains("other.txt"));
    browser.update(cx, |browser, _| {
        let row = browser
            .tree
            .rows
            .last()
            .context("Second selected file")?
            .clone();
        assert_eq!(
            browser
                .tree
                .for_action(row.clone(), browser.page)
                .action_paths()
                .len(),
            2
        );
        assert_eq!(row.action_paths(), vec![root.join("other.txt")]);
        browser.mark_row(&row, true, false);
        assert_eq!(
            browser.tree.marked,
            BTreeSet::from([root.join("changed.txt")])
        );
        assert_eq!(
            browser.selected.as_ref().and_then(|row| row.path.clone()),
            Some(root.join("changed.txt"))
        );
        anyhow::Ok(())
    })?;
    cx.simulate_keystrokes("delete");
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.active_modal::<dialog::Dialog>(cx).is_some())
    });
    cx.dispatch_action(menu::Cancel);
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_panel::<SvnPanel>(window, cx)
    });
    browser.update(cx, |browser, cx| {
        browser.repository.update(cx, |repo, _| {
            repo.snapshot.entries = ["src/nested/file.txt", "src/readme.txt"]
                .map(|name| Entry {
                    path: root.join(name),
                    state: State::Modified,
                    versioned: true,
                    ..Default::default()
                })
                .into();
        });
        browser.rebuild(cx);
        browser.select_path(&root.join("src"), cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("alt-left");
    cx.run_until_parked();
    browser.read_with(cx, |browser, _| assert_eq!(browser.tree.rows.len(), 1));
    cx.simulate_keystrokes("alt-right right right left");
    cx.run_until_parked();
    browser.read_with(cx, |browser, _| {
        assert_eq!(browser.tree.rows.len(), 4);
        assert_eq!(
            browser.selected.as_ref().and_then(|row| row.path.clone()),
            Some(root.join("src/nested"))
        );
    });
    cx.simulate_keystrokes("ctrl-f delete");
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.active_modal::<dialog::Dialog>(cx).is_none())
    });
    Ok(())
}

#[gpui::test]
async fn split_stash_and_log_selection(cx: &mut TestAppContext) {
    let result = exercise_split_pages(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_split_pages(cx: &mut TestAppContext) -> Result<()> {
    init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("stash-browser");
    create_wc(&root)?;
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(&root, json!({"changed.txt": "changed"}))
        .await;
    let project = Project::test(fs, [root.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        let mut multi = MultiWorkspace::test_new(project.clone(), window, cx);
        multi.set_random_database_id(cx);
        multi
    });
    cx.run_until_parked();
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_panel::<SvnPanel>(window, cx)
    });
    cx.run_until_parked();
    let panel = workspace
        .read_with(cx, |workspace, cx| workspace.panel::<SvnPanel>(cx))
        .context("Missing panel")?;
    let browser = panel
        .read_with(cx, |panel, _| panel.current_browser())
        .context("Missing browser")?;
    browser.update_in(cx, |browser, window, cx| {
        browser.settings.auto_check_incoming = Some(false);
        browser.change_page(Page::Stashes, window, cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("svn-log-divider").is_some());
    browser.update(cx, |browser, cx| {
        assert_eq!(browser.tree.rows.len(), 2);
        assert_eq!(browser.tree.detail_paths.len(), 3);
        assert_eq!(
            browser.tree.rows.first().map(|row| row.title.as_str()),
            Some("Manual")
        );
        assert!(
            browser
                .tree
                .rows
                .first()
                .is_some_and(|row| row.detail.contains("second line"))
        );
        browser.resize_log(0.7, cx);
        assert!((browser.stash_split - 0.7).abs() < 0.001);
        assert!((browser.log_split - 0.5).abs() < 0.001);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("enter space down space delete");
    cx.run_until_parked();
    let start = browser.read_with(cx, |browser, cx| {
        assert_eq!(
            browser.stash_checked,
            BTreeSet::from([PathBuf::from("old/b")])
        );
        assert_eq!(
            browser.selected.as_ref().map(|row| row.title.as_str()),
            Some("a")
        );
        assert!(
            workspace
                .read(cx)
                .active_modal::<dialog::Dialog>(cx)
                .is_none()
        );
        cx.global::<Registry>().test_requests.len()
    });
    cx.simulate_keystrokes("f5");
    cx.run_until_parked();
    browser.read_with(cx, |browser, cx| {
        assert_eq!(
            browser.selected.as_ref().map(|row| row.title.as_str()),
            Some("a")
        );
        assert_eq!(
            browser.stash_checked,
            BTreeSet::from([PathBuf::from("old/b")])
        );
        let mut requests = cx.global::<Registry>().test_requests.iter().skip(start);
        assert!(matches!(requests.next().map(|request| &request.operation),
            Some(Operation::Status(options)) if options.remote));
        assert!(
            requests.any(|request| matches!(
                request.operation,
                Operation::Stash(svn::StashAction::List)
            ))
        );
    });
    for (index, expected_count, should_delete) in [(0, 1, false), (0, 0, true), (1, 0, false)] {
        let start = browser.update_in(cx, |browser, window, cx| {
            let stash = browser
                .tree
                .rows
                .get(index)
                .cloned()
                .context("Missing stash")?;
            let start = cx.global::<Registry>().test_requests.len();
            browser.command(commands::Command::StashApply, Some(stash), window, cx);
            anyhow::Ok(start)
        })?;
        cx.run_until_parked();
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<dialog::Dialog>(cx).is_some()
        }));
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        browser.read_with(cx, |browser, cx| {
            let request = cx
                .global::<Registry>()
                .test_requests
                .iter()
                .skip(start)
                .find_map(|request| {
                    if let Operation::Stash(svn::StashAction::Apply {
                        paths,
                        remove_after,
                        ..
                    }) = &request.operation
                    {
                        Some((paths, remove_after))
                    } else {
                        None
                    }
                })
                .context("Missing stash apply")?;
            assert_eq!(
                (request.0.len(), *request.1),
                (expected_count, should_delete)
            );
            assert!(browser.stash_checked.is_empty());
            anyhow::Ok(())
        })?;
    }
    browser.update_in(cx, |browser, window, cx| {
        let row = browser
            .tree
            .detail_paths
            .iter()
            .find(|row| row.title == "a")
            .cloned()
            .context("Missing partial stash target")?;
        browser.check(&row, cx);
        let stash = browser
            .tree
            .rows
            .first()
            .cloned()
            .context("Missing stash")?;
        browser.command(commands::Command::StashApply, Some(stash), window, cx);
        anyhow::Ok(())
    })?;
    cx.run_until_parked();
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    browser.read_with(cx, |browser, _| {
        assert!(browser.error);
        assert_eq!(
            browser.stash_checked,
            BTreeSet::from([PathBuf::from("old/a")])
        );
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_panel::<SvnPanel>(window, cx)
    });
    browser.update_in(cx, |browser, window, cx| {
        browser.change_page(Page::Log, window, cx)
    });
    cx.run_until_parked();
    let log_positions = |cx: &mut VisualTestContext| {
        let divider = cx
            .debug_bounds("svn-log-divider")
            .context("Missing divider")?;
        let path = cx
            .debug_bounds("svn-item-0")
            .context("Missing first path")?;
        anyhow::Ok((divider.top(), path.top()))
    };
    for split in [0.5, 0.65] {
        browser.update(cx, |browser, cx| browser.resize_log(split, cx));
        cx.run_until_parked();
        let before = log_positions(cx)?;
        cx.simulate_keystrokes("f5");
        cx.run_until_parked();
        assert!(cx.debug_bounds("svn-status-message").is_some());
        assert_eq!(log_positions(cx)?, before);
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(8));
        cx.run_until_parked();
        assert!(cx.debug_bounds("svn-status-message").is_none());
        assert_eq!(log_positions(cx)?, before);
    }
    browser.update(cx, |browser, cx| {
        if let Some(top) = browser.log.first_mut() {
            top.author.clear();
            top.message = "  \n  ".into();
        }
        browser.rebuild(cx);
        assert!(
            browser.tree.rows.first().is_some_and(
                |row| row.title == "No message" && row.badge.contains("Unknown author")
            )
        );
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("down right down");
    cx.run_until_parked();
    let filter = |value: &'static str, cx: &mut VisualTestContext| {
        browser.update_in(cx, |browser, window, cx| {
            browser
                .filters
                .update(cx, |editor, cx| editor.set_text(value, window, cx));
            browser.rebuild(cx);
        });
        cx.run_until_parked();
    };
    let verify_path = |number: i32, cx: &mut VisualTestContext| {
        browser.read_with(cx, |browser, _| {
            assert!(
                matches!(browser.selected.as_ref().map(|row| &row.kind),
                Some(tree::Kind::Historical(revision, _)) if *revision == number),
                "expected r{number}"
            );
        });
    };
    verify_path(724, cx);
    filter("r690", cx);
    filter("", cx);
    verify_path(724, cx);
    filter("r690", cx);
    cx.simulate_keystrokes("right down");
    cx.run_until_parked();
    verify_path(690, cx);
    filter("", cx);
    verify_path(690, cx);
    let visible_position = |cx: &mut VisualTestContext| -> Result<gpui::Pixels> {
        let row = cx
            .debug_bounds("svn-selected-revision")
            .context("Selected row is offscreen")?;
        Ok(row.top())
    };
    let previous = visible_position(cx)?;
    browser.update(cx, |browser, cx| {
        let mut entry = browser.log.first().context("Missing history")?.clone();
        entry.revision += 1;
        browser.log.insert(0, entry);
        browser.rebuild_from(0, true, cx);
        anyhow::Ok(())
    })?;
    cx.run_until_parked();
    verify_path(690, cx);
    let current = visible_position(cx)?;
    assert!(
        (previous - current).abs() < gpui::px(1.),
        "{previous:?} -> {current:?}"
    );
    cx.simulate_resize(gpui::size(gpui::px(800.), gpui::px(360.)));
    browser.update(cx, |browser, cx| browser.resize_log(0.85, cx));
    cx.run_until_parked();
    let region = cx.debug_bounds("svn-log-split").context("Missing split")?;
    let divider = cx
        .debug_bounds("svn-log-divider")
        .context("Missing divider")?;
    browser.update(cx, |browser, cx| {
        browser.message(false, "Checked server".into(), cx);
        browser.repository.update(cx, |repository, _| {
            repository.job = Some(Default::default());
            repository.activity = "Loading history".into();
        });
    });
    cx.run_until_parked();
    let progress = cx
        .debug_bounds("svn-progress")
        .context("Missing progress")?;
    assert!(progress.top() >= divider.bottom() && progress.bottom() <= region.bottom());
    assert!(cx.debug_bounds("svn-status-message").is_none());
    assert_eq!(cx.debug_bounds("svn-log-divider"), Some(divider));
    browser.update(cx, |browser, cx| {
        browser
            .repository
            .update(cx, |repository, _| repository.job = None);
        cx.notify();
    });
    cx.run_until_parked();
    let message = cx
        .debug_bounds("svn-status-message")
        .context("Missing server status")?;
    assert!(message.top() >= divider.bottom() && message.bottom() <= region.bottom());
    assert_eq!(cx.debug_bounds("svn-log-divider"), Some(divider));
    Ok(())
}

#[gpui::test]
async fn staging_moves_and_unstaging_mixed_selections(cx: &mut TestAppContext) {
    let result = exercise_staging(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_staging(cx: &mut TestAppContext) -> Result<()> {
    init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("staging");
    create_wc(&root)?;
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(&root, json!({"new.txt":"new"})).await;
    let project = Project::test(fs, [root.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project, window, cx)
    });
    cx.run_until_parked();
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    let browser = workspace
        .read_with(cx, |workspace, cx| {
            workspace.panel::<SvnPanel>(cx)?.read(cx).current_browser()
        })
        .context("Missing browser")?;
    for (exact, omitted, excluded, accept) in [
        (false, false, false, false),
        (false, false, false, true),
        (true, true, false, false),
        (true, false, true, false),
        (true, false, false, true),
    ] {
        browser.update_in(cx, |browser, window, cx| {
            browser.settings.exclusions = vec!["other.txt".into()];
            browser.repository.update(cx, |repo, _| {
                repo.snapshot.entries = vec![
                    Entry {
                        path: root.join("new.txt"),
                        state: State::Unversioned,
                        stamp: Some((if exact { 3 } else { 4 }, 1)),
                        ..Default::default()
                    },
                    Entry {
                        path: root.join("old.txt"),
                        state: State::Missing,
                        versioned: true,
                        ..Default::default()
                    },
                ];
                if excluded {
                    repo.snapshot.entries.push(Entry {
                        path: root.join("other.txt"),
                        stamp: Some((3, 1)),
                        state: State::Unversioned,
                        ..Default::default()
                    });
                }
                if omitted {
                    repo.snapshot.entries.push(Entry {
                        path: root.join("unknown"),
                        directory: true,
                        state: State::Unversioned,
                        omitted_children: Some(svn::OmittedChildren::Limit(1000)),
                        ..Default::default()
                    });
                }
            });
            browser.rebuild(cx);
            browser.checked = BTreeSet::from([root.join("old.txt")]);
            browser.command(commands::Command::Stage, None, window, cx);
        });
        cx.run_until_parked();
        let dialog = workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<dialog::Dialog>(cx)
        });
        if exact && !omitted && !excluded {
            assert!(dialog.is_none());
            cx.update(|_, cx| {
                assert!(cx.global::<Registry>().test_requests.iter().any(|request| {
                    matches!(&request.operation, Operation::StageExactMoves { renames }
                        if renames.len() == 1 && request.selection.len() == 2)
                }));
            });
            continue;
        }
        let dialog = dialog.context("Missing move review")?;
        if accept {
            assert!(dialog.update(cx, |dialog, cx| dialog.accept_move(0, cx)));
        } else {
            cx.dispatch_action(menu::Confirm);
        }
        cx.run_until_parked();
        cx.update(|_, cx| {
            let requests = &cx.global::<Registry>().test_requests;
            let candidates = requests
                .iter()
                .rev()
                .find(|request| matches!(request.operation, Operation::RenameCandidates { .. }))
                .context("No move search")?;
            assert_eq!(candidates.selection.len(), 2);
            let (request, renames) = requests
                .iter()
                .rev()
                .find_map(|request| {
                    if let Operation::Stage { renames } = &request.operation {
                        Some((request, renames))
                    } else {
                        None
                    }
                })
                .context("Missing scheduling operation")?;
            assert_eq!(request.selection.len(), if accept { 2 } else { 1 });
            assert_eq!(!renames.is_empty(), accept);
            assert!(
                request
                    .selection
                    .iter()
                    .any(|entry| entry.path.ends_with("old.txt"))
            );
            anyhow::Ok(())
        })?;
    }
    let pair = |from: &str, to: &str, recommended| svn::RenamePair {
        source: root.join(from),
        destination: root.join(to),
        source_hash: [0; 32],
        destination_hash: [1; 32],
        similarity: 90,
        recommended,
        source_properties: [0; 32],
        destination_properties: [0; 32],
    };
    let answers = workspace.update_in(cx, |workspace, window, cx| {
        dialog::Form::new("Commit Selected Changes", "Commit")
            .check("Keep locks", true)
            .move_choice("A to B", &pair("a", "b", true))
            .move_choice("C to D", &pair("c", "d", true))
            .move_choice("E to F", &pair("e", "f", true))
            .move_choice("A to D", &pair("a", "d", false))
            .show(workspace, window, cx)
    });
    cx.run_until_parked();
    let dialog = workspace
        .read_with(cx, |workspace, cx| {
            workspace.active_modal::<dialog::Dialog>(cx)
        })
        .context("Missing move choices")?;
    assert!(dialog.update(cx, |dialog, cx| dialog.accept_move(4, cx)));
    cx.run_until_parked();
    let answers = answers.await?;
    assert!(answers.checked("Keep locks"));
    assert!(answers.checked("E to F"));
    assert!(answers.checked("A to D"));
    assert!(!answers.checked("A to B"));
    assert!(!answers.checked("C to D"));
    let folder = root.join("folder");
    for (command, row, count) in [
        (
            commands::Command::Unstage,
            Some(tree::Row::path(folder.clone(), None, true, 0, false)),
            1,
        ),
        (commands::Command::Unstage, None, 2),
        (commands::Command::UnstageAll, None, 2),
    ] {
        let start = browser.update_in(cx, |browser, window, cx| {
            let entries = [
                ("elsewhere.txt", State::Deleted),
                ("folder/added.txt", State::Added),
                ("folder/changed.txt", State::Modified),
                ("folder/conflict.txt", State::Conflicted),
                ("folder/new.txt", State::Unversioned),
            ]
            .map(|(name, state)| Entry {
                path: root.join(name),
                state,
                versioned: state != State::Unversioned,
                conflict: (state == State::Conflicted).then_some(svn::ConflictKind::Text),
                ..Default::default()
            });
            browser.checked.clear();
            if row.is_none() && command == commands::Command::Unstage {
                browser
                    .checked
                    .extend(entries.iter().map(|entry| entry.path.clone()));
            }
            browser
                .repository
                .update(cx, |repo, _| repo.snapshot.entries = entries.into());
            browser.rebuild(cx);
            let start = cx.global::<Registry>().test_requests.len();
            browser.command(command, row, window, cx);
            start
        });
        cx.run_until_parked();
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        cx.update(|_, cx| {
            let request = cx
                .global::<Registry>()
                .test_requests
                .iter()
                .skip(start)
                .find(|request| matches!(request.operation, Operation::Unstage))
                .context("Missing unstage request")?;
            assert_eq!(request.selection.len(), count);
            assert!(request.selection.iter().all(Entry::can_unstage));
            assert!(
                request
                    .selection
                    .iter()
                    .any(|entry| entry.path == folder.join("added.txt"))
            );
            anyhow::Ok(())
        })?;
    }
    Ok(())
}

#[gpui::test]
async fn editor_gutter_and_panel_shortcuts(cx: &mut TestAppContext) {
    let result = exercise_panel(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_panel(cx: &mut TestAppContext) -> Result<()> {
    use editor::Editor;
    use gpui::Focusable as _;
    use std::time::Duration;
    init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("work");
    let path = root.join("changed.txt");
    create_wc(&root)?;
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(&root, json!({"changed.txt":"Changed\n"}))
        .await;
    let project = Project::test(fs, [root.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project, window, cx)
    });
    cx.run_until_parked();
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    let browser = workspace
        .read_with(cx, |workspace, cx| {
            workspace.panel::<SvnPanel>(cx)?.read(cx).current_browser()
        })
        .context("Missing browser")?;
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(path.clone(), Default::default(), window, cx)
        })
        .await?;
    cx.run_until_parked();
    let editor = workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .context("File editor")?;
    let multi = editor.read_with(cx, |editor, _| editor.buffer().clone());
    let buffer = multi
        .read_with(cx, |multi, _| multi.as_singleton())
        .context("Buffer")?;
    let buffer_id = buffer.read_with(cx, |buffer, _| buffer.remote_id());
    browser.update_in(cx, |browser, window, cx| {
        browser.set_active(true, window, cx);
        browser.active_file_changed(path.clone(), window, cx);
    });
    for enabled in [true, false, true] {
        browser.update_in(cx, |browser, window, cx| {
            browser.settings.gutter = enabled;
            browser.schedule_gutter(true, window, cx);
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(400));
        cx.run_until_parked();
        multi.read_with(cx, |multi, cx| {
            let diff = multi.diff_for(buffer_id);
            assert_eq!(diff.is_some(), enabled);
            if let Some(diff) = diff {
                assert_eq!(diff.read(cx).base_text(cx).text(), "Original\n");
            }
        });
    }
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_panel::<SvnPanel>(window, cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-3");
    cx.run_until_parked();
    assert_eq!(
        browser.read_with(cx, |browser, _| browser.page),
        Page::Stashes
    );
    cx.simulate_keystrokes("ctrl-f");
    cx.run_until_parked();
    browser.update_in(cx, |browser, window, cx| {
        assert!(
            browser
                .filters
                .focus_handle(cx)
                .contains_focused(window, cx)
        );
    });
    cx.simulate_keystrokes("ctrl-1 down space");
    cx.run_until_parked();
    browser.read_with(cx, |browser, cx| {
        assert_eq!(browser.page, Page::Changes);
        assert!(browser.checked.contains(&path));
        assert!(
            cx.global::<Registry>()
                .test_requests
                .iter()
                .all(|request| !request.operation.uses_network())
        );
    });
    cx.simulate_keystrokes("ctrl-2");
    cx.run_until_parked();
    assert_eq!(browser.read_with(cx, |browser, _| browser.page), Page::Log);
    browser.read_with(cx, |browser, _| {
        assert_eq!(
            browser.selected.as_ref().and_then(tree::Row::revision),
            Some(725)
        );
        assert_eq!(browser.tree.detail_paths.len(), 2);
        assert!(
            browser
                .tree
                .rows
                .iter()
                .all(|row| matches!(row.kind, tree::Kind::Revision(_) | tree::Kind::More))
        );
    });
    browser.update_in(cx, |browser, window, cx| {
        browser.command(
            commands::Command::UpdateTo,
            browser.selected.clone(),
            window,
            cx,
        );
    });
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.active_modal::<dialog::Dialog>(cx).is_some());
        assert!(cx.global::<Registry>().test_requests.iter().any(|request| {
            matches!(
                request.operation,
                Operation::PreviewUpdate { revision: 725 }
            )
        }));
        assert!(
            !cx.global::<Registry>()
                .test_requests
                .iter()
                .any(|request| { matches!(request.operation, Operation::Update { .. }) })
        );
    });
    cx.dispatch_action(menu::Cancel);
    cx.run_until_parked();
    cx.simulate_keystrokes("down right down");
    cx.run_until_parked();
    browser.read_with(cx, |browser, _| {
        let selected = browser
            .selected
            .as_ref()
            .context("Missing selected log path")?;
        assert_eq!(selected.title, "file-724.rs");
        assert!(matches!(selected.kind, tree::Kind::Historical(724, _)));
        anyhow::Ok(())
    })?;
    cx.simulate_keystrokes("left left left up");
    cx.run_until_parked();
    browser.read_with(cx, |browser, _| {
        assert_eq!(
            browser.selected.as_ref().and_then(tree::Row::revision),
            Some(725)
        );
        assert_eq!(
            browser
                .tree
                .detail_paths
                .last()
                .map(|row| row.title.as_str()),
            Some("file-725.rs")
        );
    });
    cx.simulate_keystrokes("ctrl-1");
    cx.run_until_parked();
    for (filter, remote_failure) in [("nothing-matches", false), ("", true)] {
        browser.update_in(cx, |browser, window, cx| {
            browser
                .commit
                .update(cx, |editor, cx| editor.set_text("Review first", window, cx));
            browser
                .filters
                .update(cx, |editor, cx| editor.set_text(filter, window, cx));
            browser
                .repository
                .update(cx, |repo, _| repo.remote_failure = remote_failure);
            browser.rebuild(cx);
            assert_eq!(browser.checked.len(), 1);
            browser.command(commands::Command::Commit, None, window, cx);
        });
        cx.run_until_parked();
        let form = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<dialog::Dialog>(cx)
            })
            .context("Hidden changes or failed server check require review")?;
        form.read_with(cx, |form, _| {
            assert!(form.details().contains("changed.txt"));
            assert_eq!(
                form.details().contains("server check failed"),
                remote_failure
            );
        });
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();
    }
    browser.update_in(cx, |browser, window, cx| {
        browser
            .repository
            .update(cx, |repo, _| repo.remote_failure = false);
        browser
            .commit
            .update(cx, |editor, cx| editor.set_text("First draft", window, cx));
        browser.refresh(false, window, cx);
        browser.command(commands::Command::Commit, None, window, cx);
        assert!(browser.pending_command.is_some());
        browser.commit.update(cx, |editor, cx| {
            editor.set_text("Changed during refresh", window, cx)
        });
    });
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.active_modal::<dialog::Dialog>(cx).is_some());
        assert!(
            !cx.global::<Registry>()
                .test_requests
                .iter()
                .any(|request| matches!(request.operation, Operation::Commit(_)))
        );
    });
    cx.dispatch_action(menu::Cancel);
    cx.run_until_parked();
    browser.update_in(cx, |browser, window, cx| {
        browser.select_path(&path, cx);
        browser.command(
            commands::Command::Diff,
            browser.selected.clone(),
            window,
            cx,
        );
    });
    cx.run_until_parked();
    let committed_diff = workspace
        .read_with(cx, |workspace, cx| {
            workspace.active_item_as::<crate::diff::DiffView>(cx)
        })
        .context("Missing working diff")?
        .entity_id();
    browser.update_in(cx, |browser, window, cx| {
        browser.repository.update(cx, |repo, _| {
            repo.snapshot.incoming = true;
            for entry in &mut repo.snapshot.entries {
                if entry.path == path {
                    entry.incoming = svn::State::Modified;
                }
            }
        });
        browser.command(commands::Command::Commit, None, window, cx);
        assert!(
            !cx.global::<Registry>()
                .test_requests
                .iter()
                .any(|request| matches!(request.operation, Operation::Commit(_)))
        );
        browser.repository.update(cx, |repo, _| {
            for entry in &mut repo.snapshot.entries {
                if entry.path == path {
                    entry.incoming = svn::State::None;
                }
            }
        });
        browser.settings.keep_locks = true;
        browser.settings.update_after_commit = true;
        window.focus(&browser.commit.focus_handle(cx), cx);
        browser
            .commit
            .update(cx, |editor, cx| editor.set_text("From editor", window, cx));
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-enter");
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.active_modal::<dialog::Dialog>(cx).is_none());
        assert!(cx.global::<Registry>().test_requests.iter().any(|request| {
            matches!(&request.operation, Operation::Commit(options)
                if options.message == "From editor" && options.renames.is_empty() && options.update_after && options.keep_locks)
        }));
        assert!(workspace.pane_for_item_id(committed_diff).is_none());
    });
    browser.update_in(cx, |browser, window, cx| {
        assert!(browser.checked.is_empty());
        browser.select_path(&path, cx);
        window.focus(&browser.commit.focus_handle(cx), cx);
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_panel::<SvnPanel>(window, cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let comparison = workspace
        .read_with(cx, |workspace, cx| {
            workspace.active_item_as::<crate::diff::DiffView>(cx)
        })
        .context("Missing SVN comparison")?;
    comparison.read_with(cx, |view, _| assert_eq!(view.test_snapshot().0, 2));
    let count = |cx: &App| {
        cx.global::<Registry>()
            .test_requests
            .iter()
            .filter(|request| matches!(request.operation, Operation::Diff { .. }))
            .count()
    };
    let original = browser.read_with(cx, |_, cx| count(cx));
    cx.simulate_keystrokes("f5");
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert_eq!(count(cx), original + 1);
        assert_eq!(
            workspace.active_item_as::<diff::DiffView>(cx),
            Some(comparison.clone())
        );
    });
    cx.simulate_keystrokes("ctrl-u");
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.active_modal::<dialog::Dialog>(cx).is_none());
        assert_eq!(
            cx.global::<Registry>()
                .test_requests
                .iter()
                .filter(|request| matches!(
                    request.operation,
                    Operation::Update {
                        revision: svn::Revision::Head,
                        include_externals: false,
                        ..
                    }
                ))
                .count(),
            1
        );
    });
    for context in [true, false, false] {
        comparison.update_in(cx, |view, window, cx| {
            view.toggle_display(context, window, cx)
        });
        cx.run_until_parked();
        comparison.read_with(cx, |view, _| assert_eq!(view.test_snapshot().0, 2));
    }
    for (changes, expected) in [
        (1, b"first\r\nmiddle\r\nLAST\r\n"),
        (0, b"first\r\nmiddle\r\nlast\r\n"),
    ] {
        comparison.update_in(cx, |view, window, cx| view.revert(window, cx));
        cx.run_until_parked();
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        comparison.read_with(cx, |view, _| {
            assert_eq!(view.test_snapshot(), (changes, expected.as_slice()));
        });
    }
    browser.update_in(cx, |browser, window, cx| {
        browser.command(commands::Command::Undo, None, window, cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    comparison.read_with(cx, |view, _| {
        assert_eq!(
            view.test_snapshot(),
            (1, b"first\r\nmiddle\r\nLAST\r\n".as_slice())
        );
    });
    browser.update_in(cx, |browser, window, cx| {
        browser.command(commands::Command::Undo, None, window, cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    comparison.read_with(cx, |view, _| {
        assert_eq!(
            view.test_snapshot(),
            (2, b"FIRST\r\nmiddle\r\nLAST\r\n".as_slice())
        );
    });
    assert!(browser.read_with(cx, |browser, _| browser.undo.is_empty()));
    Ok(())
}

#[gpui::test]
async fn project_command_waits_for_refresh_in_another_working_copy(cx: &mut TestAppContext) {
    let result = exercise_switch(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_switch(cx: &mut TestAppContext) -> Result<()> {
    init_test(cx);
    let directory = tempfile::tempdir()?;
    let fs = FakeFs::new(cx.executor());
    let first = directory.path().join("first");
    let second = directory.path().join("second");
    for root in [&first, &second] {
        create_wc(root)?;
        fs.insert_tree(root, json!({"changed.txt":"new"})).await;
    }
    let project = Project::test(fs, [first.as_path(), second.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project, window, cx)
    });
    cx.run_until_parked();
    let panel = multi
        .read_with(cx, |multi, cx| {
            multi.workspace().read(cx).panel::<SvnPanel>(cx)
        })
        .context("Missing panel")?;
    let browser = panel
        .update_in(cx, |panel, window, cx| {
            let current = panel.current_browser()?;
            let next = if current.read(cx).root.path == first {
                &second
            } else {
                &first
            };
            let path = next.join("changed.txt");
            let browser = panel.for_command(Some(&path), window, cx)?;
            browser.update(cx, |browser, cx| {
                browser.set_active(true, window, cx);
                browser.command(
                    commands::Command::FileLog,
                    Some(tree::Row::path(path, None, false, 0, false)),
                    window,
                    cx,
                );
            });
            Some(browser)
        })
        .context("Missing second browser")?;
    cx.run_until_parked();
    browser.read_with(cx, |browser, cx| {
        let requests = &cx.global::<Registry>().test_requests;
        assert_eq!(browser.page, Page::Log);
        let expected = browser.root.path.join("changed.txt");
        assert!(requests.iter().any(|request| {
            request.root == browser.root.path
                && matches!(&request.operation, Operation::Log { path: Some(path), .. } if path == &expected)
        }));
        assert!(browser.pending_command.is_none());
    });
    browser.update_in(cx, |browser, window, cx| {
        assert_eq!(browser.log.len(), 100);
        browser.selected = browser.tree.rows.first().cloned();
        browser.filters.update(cx, |editor, cx| {
            editor.set_text("author:lee r42", window, cx)
        });
    });
    cx.run_until_parked();
    browser.update_in(cx, |browser, window, cx| {
        browser.search_all = true;
        browser.more_log(window, cx);
    });
    cx.run_until_parked();
    browser.update_in(cx, |browser, window, cx| {
        assert!(!browser.search_all);
        assert!(browser.log_exhausted);
        assert_eq!(browser.log.len(), 725);
        assert!(
            browser
                .tree
                .rows
                .iter()
                .all(|row| row.kind != tree::Kind::More)
        );
        assert_eq!(browser.tree.rows.len(), 1);
        assert_eq!(
            browser
                .tree
                .detail_paths
                .last()
                .map(|row| row.title.as_str()),
            Some("file-42.rs")
        );
        assert_eq!(
            browser.tree.rows.first().and_then(tree::Row::revision),
            Some(42)
        );
        browser.change_page(Page::Changes, window, cx);
        browser.change_page(Page::Log, window, cx);
    });
    cx.run_until_parked();
    browser.update_in(cx, |browser, window, cx| {
        assert_eq!(browser.log.len(), 725);
        assert!(browser.log_exhausted);
        assert_eq!(browser.tree.rows.first().and_then(tree::Row::revision), Some(42));
        assert!(cx.global::<Registry>().test_requests.iter().any(|request| {
            matches!(&request.operation, Operation::Log { path: Some(path), limit: 1, .. } if path.ends_with("changed.txt"))
        }));
        browser.refresh_page(window, cx);
    });
    cx.run_until_parked();
    let requests = browser.update_in(cx, |browser, _, cx| {
        browser.stash_checked.insert(PathBuf::from("saved.txt"));
        browser.repository.update(cx, |repository, cx| {
            repository.invalidated = true;
            cx.notify();
        });
        cx.global::<Registry>().test_requests.len()
    });
    cx.run_until_parked();
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(400));
    cx.run_until_parked();
    browser.update_in(cx, |browser, window, cx| {
        assert!(browser.stash_checked.contains(Path::new("saved.txt")));
        assert!(
            cx.global::<Registry>()
                .test_requests
                .iter()
                .skip(requests)
                .all(|request| !matches!(request.operation, Operation::Log { .. }))
        );
        assert_eq!(browser.log.len(), 725);
        browser
            .filters
            .update(cx, |editor, cx| editor.clear(window, cx));
        browser.rebuild(cx);
        assert_eq!(
            browser.selected.as_ref().and_then(tree::Row::revision),
            Some(725)
        );
        assert!(
            browser
                .tree
                .rows
                .iter()
                .any(|row| row.badge.starts_with("BASE · r3 "))
        );
        browser.filters.update(cx, |editor, cx| {
            editor.set_text("\"Details Subject\"", window, cx)
        });
        browser.rebuild(cx);
        assert!(browser.tree.rows.is_empty());
        let missing = browser.root.path.join("failed.txt");
        browser.command(
            commands::Command::FileLog,
            Some(tree::Row::path(missing, None, false, 0, false)),
            window,
            cx,
        );
    });
    cx.run_until_parked();
    browser.update_in(cx, |browser, window, cx| {
        assert!(browser.log.is_empty() && browser.tree.rows.is_empty());
        assert!(
            browser
                .log_path
                .as_ref()
                .is_some_and(|path| path.ends_with("failed.txt"))
        );
        assert!(browser.error);
        browser.change_page(Page::Locks, window, cx);
    });
    cx.run_until_parked();
    browser.update_in(cx, |browser, window, cx| {
        assert_eq!(browser.tree.rows.len(), 2);
        assert!(!browser.error);
        browser.command(commands::Command::ShowUnlocked, None, window, cx);
    });
    cx.run_until_parked();
    browser.update(cx, |browser, cx| {
        assert_eq!(browser.tree.rows.len(), 3);
        assert!(browser.lock_files.is_some());
        browser.repository.update(cx, |repository, cx| {
            if let Some(entry) = repository
                .locks
                .get_mut(&browser.root.path.join("elsewhere.txt"))
                && let Some(lock) = &mut entry.remote_lock
            {
                lock.owner = "new owner".into();
                lock.token = "updated".into();
            }
            repository.version += 1;
            cx.notify();
        });
    });
    cx.run_until_parked();
    browser.update_in(cx, |browser, window, cx| {
        assert!(
            browser
                .tree
                .rows
                .iter()
                .any(|row| row.detail.contains("new owner"))
        );
        browser.command(commands::Command::ShowUnlocked, None, window, cx);
        assert_eq!(browser.tree.rows.len(), 2);
        for row in browser.tree.rows.clone() {
            browser.check(&row, cx);
        }
        assert_eq!(browser.selected_locks(true, cx).len(), 1);
        assert_eq!(browser.selected_locks(false, cx).len(), 1);
        assert!(browser.checked.is_empty());
        browser
            .filters
            .update(cx, |editor, cx| editor.set_text("elsewhere", window, cx));
        browser.switch_page(Page::Changes, false, window, cx);
        assert_eq!(browser.filters.read(cx).text(cx), "");
        browser.switch_page(Page::Locks, false, window, cx);
        assert_eq!(browser.filters.read(cx).text(cx), "elsewhere");
        browser.command(commands::Command::Break, None, window, cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    browser.read_with(cx, |browser, cx| {
        assert!(browser.error);
        assert!(
            cx.global::<Registry>()
                .test_requests
                .iter()
                .all(|request| !matches!(request.operation, Operation::Unlock(_)))
        );
    });
    Ok(())
}

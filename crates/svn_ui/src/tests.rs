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
        Operation::Unlock(_) => Ok(Reply::Completed("Unlocked".into())),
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
            Ok(Reply::Candidates(vec![svn::RenamePair {
                source: request.root.join("old.txt"),
                destination: request.root.join("new.txt"),
                source_hash: [0; 32],
                destination_hash: [0; 32],
                similarity: 100,
            }]))
        }
        Operation::Stage { .. } => Ok(Reply::Completed("Scheduled".into())),
        Operation::Unstage => Ok(Reply::Completed("Unstaged".into())),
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
                checked_millis: options.remote.then_some(1),
                incoming: false,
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
                        paths: vec![],
                    })
                    .collect(),
            })
        }
        Operation::Base { .. } => Ok(Reply::Base(Some("Original\n".into()))),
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
        Operation::Stash(svn::StashAction::List) => Ok(Reply::Stashes {
            stashes: Vec::new(),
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
    let result = exercise_subfolder_trust(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

async fn exercise_subfolder_trust(cx: &mut TestAppContext) -> Result<()> {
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
    for id in ids {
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
            assert!(workspace.panel::<SvnPanel>(cx).is_none());
            assert!(cx.global::<Registry>().test_requests.is_empty());
        });
    }
    cx.dispatch_action(DetectWorkingCopy);
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Enable for This Workspace");
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.panel::<SvnPanel>(cx).is_some());
        assert!(
            cx.global::<Registry>()
                .test_requests
                .iter()
                .all(|request| request.root == root)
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
        browser.change_page(Page::Files, window, cx);
    });
    cx.run_until_parked();
    assert!(first_browser.read_with(cx, |browser, _| !browser.files.is_empty()));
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
        vec![root.join("a/foo.txt"), root.join("b/foo.txt")]
    );
    assert_eq!(target.visible_changes.as_deref(), Some(&tree.marked));
    assert_eq!(
        target.visible_lock_files.as_deref(),
        Some(target.action_paths().as_slice())
    );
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
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(&root, json!({"changed.txt":"changed","other.txt":"other"}))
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
    for accept in [false, true] {
        browser.update_in(cx, |browser, window, cx| {
            browser.repository.update(cx, |repo, _| {
                repo.snapshot.entries = vec![
                    Entry {
                        path: root.join("new.txt"),
                        state: State::Unversioned,
                        ..Default::default()
                    },
                    Entry {
                        path: root.join("old.txt"),
                        state: State::Missing,
                        versioned: true,
                        ..Default::default()
                    },
                ];
            });
            browser.rebuild(cx);
            browser.checked = BTreeSet::from([root.join("old.txt")]);
            browser.command(commands::Command::Stage, None, window, cx);
        });
        cx.run_until_parked();
        let dialog = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<dialog::Dialog>(cx)
            })
            .context("Missing move review")?;
        if accept {
            assert!(dialog.update(cx, |dialog, cx| dialog.accept_move(cx)));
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
                conflicted: state == State::Conflicted,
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
    cx.simulate_keystrokes("ctrl-2");
    cx.run_until_parked();
    assert_eq!(
        browser.read_with(cx, |browser, _| browser.page),
        Page::Files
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
    browser.update_in(cx, |browser, window, cx| {
        window.focus(&browser.commit.focus_handle(cx), cx);
        browser
            .commit
            .update(cx, |editor, cx| editor.set_text("From editor", window, cx));
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-enter");
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.active_modal::<dialog::Dialog>(cx).is_some());
    });
    cx.dispatch_action(menu::Cancel);
    cx.run_until_parked();
    browser.read_with(cx, |browser, cx| {
        assert_eq!(browser.commit.read(cx).text(cx), "From editor")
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
        assert!(workspace.active_modal::<dialog::Dialog>(cx).is_some());
    });
    cx.dispatch_action(menu::Cancel);
    cx.run_until_parked();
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
                .any(|row| row.title.starts_with("BASE · r3 "))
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

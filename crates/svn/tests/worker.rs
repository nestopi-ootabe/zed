#![cfg(all(windows, target_pointer_width = "64"))]

use anyhow::{Context, Result, bail, ensure};
use std::{fs, path::PathBuf, process::Command};
use svn::*;

struct Project {
    directory: tempfile::TempDir,
    url: String,
    executable: PathBuf,
}

struct Copy<'a> {
    project: &'a Project,
    root: PathBuf,
    backend: Backend,
}

impl Project {
    #[allow(
        clippy::disallowed_methods,
        reason = "svnadmin prepares the fixture on a synchronous test thread"
    )]
    fn new() -> Result<Self> {
        let executable = std::env::var_os("ZED_SVN_TEST_EXECUTABLE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_zed-svn")));
        let directory = tempfile::tempdir()?;
        let repository = directory.path().join("repo");
        let admin = executable
            .parent()
            .context("Worker directory")?
            .join("svn/bin/svnadmin.exe");
        let status = Command::new(&admin)
            .arg("create")
            .arg(&repository)
            .status()
            .with_context(|| format!("Install SVN runtime first. Missing {}", admin.display()))?;
        ensure!(status.success(), "Creating repository");
        fs::create_dir(directory.path().join("config"))?;
        let url = url::Url::from_directory_path(repository)
            .map_err(|()| anyhow::anyhow!("Invalid repository path"))?
            .to_string()
            .trim_end_matches('/')
            .to_owned();
        Ok(Self {
            directory,
            url,
            executable,
        })
    }

    fn checkout(&self, name: &str, subdirectory: &str) -> Result<Copy<'_>> {
        let root = self.directory.path().join(name);
        let backend = Backend::with_executable(root.clone(), self.executable.clone());
        let copy = Copy {
            project: self,
            root,
            backend,
        };
        let url = format!("{}{subdirectory}", self.url);
        copy.run(
            Operation::Checkout {
                url,
                revision: Revision::Head,
                include_externals: false,
            },
            vec![],
        )?;
        Ok(copy)
    }
}

impl Copy<'_> {
    fn request(&self, operation: Operation) -> Request {
        let mut request = Request::new(
            &self.root,
            &self.project.directory.path().join("storage"),
            operation,
        );
        request.config = Some(self.project.directory.path().join("config"));
        request
    }

    fn run(&self, operation: Operation, selection: Vec<Entry>) -> Result<Reply> {
        let mut request = self.request(operation);
        request.selection = selection;
        self.backend.execute(request, &Job::default())
    }

    fn status(&self, remote: bool) -> Result<Snapshot> {
        let Reply::Status(snapshot) = self.run(
            Operation::Status(StatusOptions {
                remote,
                ..Default::default()
            }),
            vec![],
        )?
        else {
            bail!("No status")
        };
        Ok(snapshot)
    }

    fn file(&self, path: &str, remote: bool) -> Result<Entry> {
        let path = self.root.join(path);
        let Reply::Inspect { entry, .. } = self.run(Operation::Inspect { path, remote }, vec![])?
        else {
            bail!("Missing inspection result")
        };
        Ok(entry)
    }

    fn change(&self, path: &str) -> Result<Entry> {
        self.status(false)?
            .entries
            .into_iter()
            .find(|entry| entry.path == self.root.join(path))
            .with_context(|| format!("No change for {path}"))
    }

    fn commit(&self, selection: Vec<Entry>) -> Result<()> {
        self.run(
            Operation::Commit(CommitOptions {
                message: "作業内容\nsecond line".into(),
                ..Default::default()
            }),
            selection,
        )?;
        Ok(())
    }

    fn update(&self, revision: Revision) -> Result<()> {
        let approved = if let Revision::Number(number) = revision {
            let Reply::UpdatePreview { fingerprint, .. } =
                self.run(Operation::PreviewUpdate { revision: number }, vec![])?
            else {
                bail!("Missing update preview")
            };
            Some(fingerprint)
        } else {
            None
        };
        self.run(
            Operation::Update {
                revision,
                include_externals: false,
                approved,
            },
            vec![],
        )?;
        Ok(())
    }

    fn diff(&self, comparison: Comparison) -> Result<Diff> {
        let Reply::Diff(diff) = self.run(
            Operation::Diff {
                comparison,
                limit: DEFAULT_DIFF_LIMIT,
            },
            vec![],
        )?
        else {
            bail!("No diff")
        };
        Ok(diff)
    }

    fn stash(&self, selection: Vec<Entry>) -> Result<String> {
        self.run(
            Operation::Stash(StashAction::Create {
                message: "テスト".into(),
                unlock: false,
            }),
            selection,
        )?;
        self.stashes()?
            .first()
            .map(|item| item.id.clone())
            .context("Missing stash")
    }

    fn stashes(&self) -> Result<Vec<StashSummary>> {
        let Reply::Stashes { stashes, .. } =
            self.run(Operation::Stash(StashAction::List), vec![])?
        else {
            bail!("No stashes")
        };
        Ok(stashes)
    }
}

#[test]
fn cancelled_checkout_can_stop_a_stalled_worker_then_reconnect() -> Result<()> {
    use std::{
        net::{Ipv4Addr, TcpListener},
        time::{Duration, Instant},
    };

    let project = Project::new()?;
    let root = project.directory.path().join("stalled");
    let copy = Copy {
        project: &project,
        root: root.clone(),
        backend: Backend::with_executable(root, project.executable.clone()),
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let request = copy.request(Operation::Checkout {
        url: format!("svn://{}/", listener.local_addr()?),
        revision: Revision::Head,
        include_externals: false,
    });
    let job = Job::default();
    assert!(job.force_stop().is_err());
    std::thread::scope(|scope| -> Result<()> {
        let active = scope.spawn(|| copy.backend.execute(request, &job));
        let start = Instant::now();
        let connection = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && !active.is_finished()
                        && start.elapsed() < Duration::from_secs(15) =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => {
                    job.cancel()?;
                    job.force_stop()?;
                    return Err(error).context("Waiting for loopback checkout");
                }
            }
        };
        job.cancel()?;
        job.force_stop()?;
        drop(connection);
        let result = active
            .join()
            .map_err(|_| anyhow::anyhow!("Worker thread failed"))?;
        assert!(result.is_err());
        Ok(())
    })?;
    assert!(matches!(
        copy.run(Operation::ReadGlobalIgnores, Vec::new())?,
        Reply::GlobalIgnores { .. }
    ));
    job.force_stop()?;
    assert!(matches!(
        copy.run(Operation::ReadGlobalIgnores, Vec::new())?,
        Reply::GlobalIgnores { .. }
    ));
    Ok(())
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "A foreground svnserve on loopback provides a temporary private repository for the integration test"
)]
fn authenticated_checkout_and_commit_do_not_store_session_credentials() -> Result<()> {
    use std::{
        net::{Ipv4Addr, TcpListener, TcpStream},
        process::{Child, Stdio},
        time::{Duration, Instant},
    };

    struct Server(Child);
    impl Drop for Server {
        fn drop(&mut self) {
            if let Err(error) = self.0.kill() {
                eprintln!("Stopping the temporary SVN server failed. {error}");
            }
            if let Err(error) = self.0.wait() {
                eprintln!("Reaping the temporary SVN server failed. {error}");
            }
        }
    }
    let project = Project::new()?;
    let root = project.directory.path().join("repo");
    let server = project
        .executable
        .parent()
        .context("Missing test binaries")?
        .join("svn/bin/svnserve.exe");
    let username = "fixture";
    let password = format!("temporary-{}", now_millis());
    fs::write(
        root.join("conf/svnserve.conf"),
        "[general]\nanon-access = none\nauth-access = write\npassword-db = passwd\nrealm = zed-svn-tests\n",
    )?;
    fs::write(
        root.join("conf/passwd"),
        format!("[users]\n{username} = {password}\n"),
    )?;
    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?;
    let external = project.directory.path().join("external");
    let external_password = format!("external-{}", now_millis());
    ensure!(
        Command::new(server.with_file_name("svnadmin.exe"))
            .arg("create")
            .arg(&external)
            .status()?
            .success()
    );
    fs::write(
        external.join("conf/svnserve.conf"),
        "[general]\nanon-access = none\nauth-access = write\npassword-db = passwd\nrealm = zed-other-repository\n",
    )?;
    fs::write(
        external.join("conf/passwd"),
        format!("[users]\nexternal-user = {external_password}\n"),
    )?;
    let seed = project.checkout("initial", "")?;
    seed.run(
        Operation::SetProperty {
            name: "svn:externals".into(),
            expected: None,
            value: Some(format!("svn://{socket}/external checkout-lib\n").into_bytes()),
        },
        vec![seed.file("", false)?],
    )?;
    seed.commit(seed.status(false)?.entries)?;
    let mut server = Server(
        Command::new(server)
            .args([
                "--daemon",
                "--foreground",
                "--listen-host",
                "127.0.0.1",
                "--listen-port",
            ])
            .arg(socket.port().to_string())
            .arg("--root")
            .arg(project.directory.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()?,
    );
    let start = Instant::now();
    while TcpStream::connect_timeout(&socket, Duration::from_millis(100)).is_err() {
        ensure!(
            server.0.try_wait()?.is_none() && start.elapsed() < Duration::from_secs(10),
            "Cannot start test svnserve"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let local = project.directory.path().join("private");
    let copy = Copy {
        project: &project,
        root: local.clone(),
        backend: Backend::with_executable(local.clone(), project.executable.clone()),
    };
    let credentials = Credentials {
        username: username.into(),
        password,
    };
    let mut checkout = copy.request(Operation::Checkout {
        url: format!("svn://{socket}/repo"),
        revision: Revision::Head,
        include_externals: false,
    });
    for (cancel, update) in [(true, false), (false, false), (false, true)] {
        let job = Job::interactive_transfer();
        let mut request = checkout.clone();
        request.operation = if update {
            fs::write(seed.root.join("new.txt"), "incoming")?;
            seed.commit(seed.status(false)?.entries)?;
            Operation::Update {
                revision: Revision::Head,
                include_externals: true,
                approved: None,
            }
        } else {
            Operation::Checkout {
                url: format!("svn://{socket}/repo"),
                revision: Revision::Head,
                include_externals: true,
            }
        };
        request.root = project
            .directory
            .path()
            .join(if cancel { "cancel" } else { "interactive" });
        let backend = Backend::with_executable(request.root.clone(), project.executable.clone());
        if update {
            let mut invalid = request.clone();
            invalid.credentials = Some(credentials.clone());
            ensure!(backend.execute(invalid, &job).is_err());
            ensure!(!request.root.join("new.txt").exists());
        }
        std::thread::scope(|scope| -> Result<()> {
            let task = scope.spawn(|| backend.execute(request, &job));
            let start = Instant::now();
            let mut realms = Vec::new();
            let mut rejected_stale = true;
            while !task.is_finished() {
                if start.elapsed() > Duration::from_secs(20) {
                    job.cancel()?;
                    job.force_stop()?;
                    bail!("Timed out during SVN transfer with externals")
                }
                let Some(prompt) = job.auth_challenge() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let mut other = prompt.clone();
                other.realm = "unrelated".into();
                rejected_stale &= job.sign_in(&other, credentials.clone()).is_err();
                realms.push((prompt.realm.clone(), prompt.attempt));
                if cancel {
                    job.cancel()?;
                    continue;
                }
                let reply = if prompt.realm.contains("zed-svn-tests") {
                    credentials.clone()
                } else if prompt.realm.contains("zed-other-repository") {
                    Credentials {
                        username: "external-user".into(),
                        password: external_password.clone(),
                    }
                } else {
                    job.cancel()?;
                    bail!("Unexpected authentication realm")
                };
                if let Err(error) = job.sign_in(&prompt, reply) {
                    job.cancel()?;
                    return Err(error);
                }
            }
            let result = task
                .join()
                .map_err(|_| anyhow::anyhow!("SVN transfer thread failed"))?;
            ensure!(
                rejected_stale
                    && realms.first().is_some_and(
                        |(realm, attempt)| *attempt == 1 && realm.contains("zed-svn-tests")
                    ),
                "Expected a repository prompt, received {realms:?} and {result:?}"
            );
            ensure!(job.auth_challenge().is_none());
            if cancel {
                ensure!(result.is_err());
            } else {
                ensure!(matches!(result?, Reply::Completed(_)));
                ensure!(
                    realms.len() == 2
                        && realms.last().is_some_and(|(realm, attempt)| *attempt == 1
                            && realm.contains("zed-other-repository")),
                    "Expected an independent external sign-in, received {realms:?}"
                );
                ensure!(
                    project
                        .directory
                        .path()
                        .join("interactive/checkout-lib/.svn/wc.db")
                        .is_file()
                );
                if update {
                    ensure!(
                        fs::read_to_string(project.directory.path().join("interactive/new.txt"))?
                            == "incoming"
                    );
                } else {
                    ensure!(job.checkout_progress().is_some());
                }
            }
            Ok(())
        })?;
    }
    checkout.credentials = Some(credentials.clone());
    copy.backend.execute(checkout, &Job::default())?;
    fs::write(local.join("private.txt"), "saved")?;
    let info = copy.status(false)?.info;
    let mut commit = copy.request(Operation::Commit(CommitOptions {
        message: "Authenticated commit".into(),
        ..Default::default()
    }));
    commit.credentials = Some(credentials.clone());
    commit.selection = vec![copy.change("private.txt")?];
    commit.identity = Some((info.repository_uuid.clone(), info.url.clone()));
    copy.backend.execute(commit, &Job::default())?;
    let mut history = copy.request(Operation::Log {
        path: None,
        start: Revision::Head,
        limit: 1,
    });
    history.identity = Some((info.repository_uuid, info.url));
    assert!(
        copy.backend
            .execute(history.clone(), &Job::default())
            .is_err()
    );
    history.credentials = Some(credentials);
    let Reply::Log { entries: log, .. } = copy.backend.execute(history, &Job::default())? else {
        bail!("Missing private history")
    };
    assert_eq!(
        log.first().map(|entry| entry.author.as_str()),
        Some(username)
    );
    let cache = project.directory.path().join("config/auth/svn.simple");
    assert!(!cache.exists() || fs::read_dir(cache)?.next().is_none());
    Ok(())
}

#[test]
fn global_ignores_apply_to_all_copies_and_folder_properties_are_scoped() -> Result<()> {
    let project = Project::new()?;
    let first = project.checkout("first", "")?;
    let second = project.checkout("second", "")?;
    let config = project.directory.path().join("config/config");
    let original = "[auth]\r\nstore-passwords = no\r\n[miscellany]\r\n# global-ignores = old\r\n";
    fs::write(&config, original)?;
    let Reply::GlobalIgnores {
        path,
        configured,
        fingerprint,
        effective,
    } = first.run(Operation::ReadGlobalIgnores, vec![])?
    else {
        bail!("No user config")
    };
    assert_eq!(path, config);
    assert!(configured.is_none() && effective.iter().any(|item| item == "*.o"));
    for copy in [&first, &second] {
        fs::create_dir(copy.root.join("temp"))?;
        for file in [
            "temp/debug.cache",
            "temp/file.生成",
            "temp/keep.txt",
            "output.cache",
            "folder-only.tmp",
        ] {
            fs::write(copy.root.join(file), "text")?;
        }
        assert!(copy.change("output.cache").is_ok());
    }
    let stale = second.change("temp/debug.cache")?;
    let edit = Operation::WriteGlobalIgnores {
        fingerprint,
        patterns: Some("*.cache\n*.生成".into()),
    };
    let guard = fs::File::options()
        .read(true)
        .write(true)
        .open(project.directory.path().join("storage/config.lock"))?;
    guard.try_lock_shared()?;
    assert!(first.run(edit.clone(), vec![]).is_err());
    second.run(Operation::ReadGlobalIgnores, vec![])?;
    assert_eq!(fs::read_to_string(&config)?, original);
    guard.unlock()?;
    guard.try_lock()?;
    assert!(second.run(Operation::ReadGlobalIgnores, vec![]).is_err());
    assert!(
        second
            .run(Operation::Stage { renames: vec![] }, vec![stale.clone()])
            .is_err()
    );
    guard.unlock()?;
    let mut self_reference = edit.clone();
    if let Operation::WriteGlobalIgnores { patterns, .. } = &mut self_reference {
        *patterns = Some("%(Global-Ignores)s *.secret".into());
    }
    assert!(first.run(self_reference, vec![]).is_err());
    assert_eq!(fs::read_to_string(&config)?, original);
    first.run(edit.clone(), vec![])?;
    assert!(
        second
            .run(Operation::Stage { renames: vec![] }, vec![stale.clone()])
            .is_err()
    );
    assert!(second.commit(vec![stale]).is_err());
    assert_eq!(
        fs::read_to_string(second.root.join("temp/debug.cache"))?,
        "text"
    );
    let updated = fs::read_to_string(&config)?;
    assert!(
        updated.contains("global-ignores = *.cache *.生成\r\n")
            && updated.contains("store-passwords = no")
            && updated.contains("# global-ignores = old")
    );
    assert!(second.run(edit, vec![]).is_err());
    assert_eq!(fs::read_to_string(&config)?, updated);
    let Reply::Expanded(children) =
        second.run(Operation::ExpandSelection, vec![second.change("temp")?])?
    else {
        bail!("No expanded folder")
    };
    assert_eq!(children.len(), 2);
    assert!(
        children
            .iter()
            .any(|entry| entry.path.ends_with("keep.txt"))
    );
    assert!(
        children
            .iter()
            .all(|entry| !entry.path.ends_with("debug.cache"))
    );
    for copy in [&first, &second] {
        let snapshot = copy.status(false)?;
        for file in ["temp/debug.cache", "temp/file.生成", "output.cache"] {
            ensure!(
                !snapshot
                    .entries
                    .iter()
                    .any(|entry| entry.path == copy.root.join(file)),
                "Ignored file {file} in snapshot"
            );
        }
        assert!(
            snapshot
                .entries
                .iter()
                .any(|entry| entry.path == copy.root.join("temp/keep.txt"))
        );
    }
    let folder = first.file("", false)?;
    fs::write(first.root.join("temp/My Secret.txt"), "private")?;
    fs::write(first.root.join("My Secret.txt"), "private")?;
    fs::write(first.root.join("temp/Secret.txt"), "public")?;
    let stale = first.change("temp/My Secret.txt")?;
    first.run(
        Operation::EditFolderIgnores {
            expected: None,
            patterns: Some("*.tmp\nMy Secret.txt\n*.other".into()),
        },
        vec![folder],
    )?;
    let entries = first.status(false)?.entries;
    assert!(first.stash(vec![stale]).is_err());
    assert_eq!(
        fs::read_to_string(first.root.join("temp/My Secret.txt"))?,
        "private"
    );
    assert!(
        !entries
            .iter()
            .any(|entry| entry.path.ends_with("My Secret.txt"))
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry.path.ends_with("Secret.txt"))
    );
    assert!(first.change("folder-only.tmp").is_err());
    assert!(second.change("folder-only.tmp").is_ok());
    let folder = first.file("", false)?;
    assert!(
        first
            .run(
                Operation::EditFolderIgnores {
                    expected: None,
                    patterns: None
                },
                vec![folder]
            )
            .is_err()
    );
    let Reply::GlobalIgnores {
        fingerprint,
        effective,
        ..
    } = second.run(Operation::ReadGlobalIgnores, vec![])?
    else {
        bail!("No config")
    };
    assert_eq!(effective, ["*.cache", "*.生成"]);
    second.run(
        Operation::WriteGlobalIgnores {
            fingerprint,
            patterns: None,
        },
        vec![],
    )?;
    assert_eq!(fs::read_to_string(&config)?, original);
    assert!(first.change("output.cache").is_ok());
    fs::write(
        &config,
        "[miscellany]\ncommon = *.cache\nglobal-ignores = %(common)s *.生成\n",
    )?;
    let Reply::GlobalIgnores {
        configured,
        effective,
        ..
    } = first.run(Operation::ReadGlobalIgnores, vec![])?
    else {
        bail!("No interpolated config")
    };
    assert_eq!(configured.as_deref(), Some("%(common)s *.生成"));
    assert_eq!(effective, ["*.cache", "*.生成"]);
    Ok(())
}

#[test]
fn config_round_trip_preserves_the_user_file_and_resets_defaults() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("config-test", "")?;
    let path = project.directory.path().join("config/config");
    let header = "\u{feff}# User options\r\n[MiScellany]\r\n";
    let tail = "# keep\r\n[auth]\r\nstore-passwords = no\r\n";
    let original = format!("{header}GLOBAL-Ignores: *.生成  *.tmp\r\n   #*# *.o\r\n{tail}");
    fs::write(&path, &original)?;
    let sample = copy.root.join("data.o");
    fs::write(&sample, "source")?;
    let read = || -> Result<_> {
        let Reply::GlobalIgnores {
            fingerprint,
            configured,
            effective,
            ..
        } = copy.run(Operation::ReadGlobalIgnores, vec![])?
        else {
            bail!("Missing config")
        };
        Ok((fingerprint, configured, effective))
    };
    let save = |fingerprint: String, patterns: Option<&str>| {
        copy.run(
            Operation::WriteGlobalIgnores {
                fingerprint,
                patterns: patterns.map(str::to_owned),
            },
            vec![],
        )
    };
    let (fingerprint, _, effective) = read()?;
    assert_eq!(effective, ["*.生成", "*.tmp", "#*#", "*.o"]);
    assert!(copy.change("data.o").is_err());
    let stream = path.with_file_name("config:zed-test");
    let alternate_streams = fs::write(&stream, "retain").is_ok();
    save(fingerprint, Some(""))?;
    let (fingerprint, configured, effective) = read()?;
    assert_eq!(configured.as_deref(), Some(""));
    assert!(effective.is_empty());
    assert!(copy.change("data.o").is_ok());
    assert_eq!(
        fs::read_to_string(&path)?,
        format!("{header}global-ignores = \r\n{tail}")
    );
    save(fingerprint, None)?;
    let (fingerprint, configured, effective) = read()?;
    assert!(configured.is_none());
    assert!(effective.iter().any(|item| item == "*.o"));
    assert!(copy.change("data.o").is_err());
    let reset = format!("{header}{tail}");
    assert_eq!(fs::read_to_string(&path)?, reset);
    if alternate_streams {
        assert_eq!(fs::read_to_string(stream)?, "retain");
    }
    let link = project.directory.path().join("linked-config");
    if fs::hard_link(&path, &link).is_ok() {
        assert!(save(fingerprint, Some("*.test")).is_err());
        assert_eq!(fs::read_to_string(&path)?, reset);
        assert_eq!(fs::read_to_string(&link)?, reset);
    }
    Ok(())
}

#[test]
fn changes_limit_large_unversioned_trees_but_review_all_selected_children() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("copy", "")?;
    let folder = copy.root.join("generated");
    fs::create_dir(&folder)?;
    for number in 0..1000 {
        fs::write(folder.join(format!("{number}.dat")), "x")?;
    }
    assert_eq!(copy.status(false)?.entries.len(), 1001);
    fs::write(folder.join("1000.dat"), "last")?;
    fs::write(copy.root.join("outside.txt"), "unrelated")?;
    let snapshot = copy.status(false)?;
    assert_eq!(snapshot.entries.len(), 2);
    let parent = snapshot
        .entries
        .into_iter()
        .find(|entry| entry.path == folder)
        .context("Missing unversioned directory")?;
    assert_eq!(
        parent.omitted_children,
        Some(svn::OmittedChildren::Limit(1000))
    );
    let Reply::Expanded(selected) = copy.run(Operation::ExpandSelection, vec![parent])? else {
        bail!("No expanded selection")
    };
    assert_eq!(selected.len(), 1002);
    assert!(selected.iter().all(|entry| entry.path.starts_with(&folder)));
    let Reply::Status(files) = copy.run(
        Operation::Status(StatusOptions {
            directory: Some(folder),
            ..Default::default()
        }),
        vec![],
    )?
    else {
        bail!("No file list")
    };
    assert_eq!(files.entries.len(), 1001);
    copy.commit(vec![
        selected
            .into_iter()
            .find(|item| item.path.ends_with("1000.dat"))
            .context("Child missing")?,
    ])?;
    assert_eq!(copy.file("generated/1000.dat", false)?.state, State::Normal);
    assert_eq!(
        copy.file("generated/0.dat", false)?.state,
        State::Unversioned
    );
    Ok(())
}

#[test]
fn inherited_ignores_and_directory_delete_safety() -> Result<()> {
    let project = Project::new()?;
    let main = project.checkout("main", "")?;
    fs::create_dir_all(main.root.join("trunk/app/data"))?;
    fs::write(main.root.join("trunk/app/data/kept.txt"), "tracked")?;
    main.commit(main.status(false)?.entries)?;
    main.run(
        Operation::EditFolderIgnores {
            expected: None,
            patterns: Some("*.secret\n[abc\nMy File*.bin".into()),
        },
        vec![main.file("trunk", false)?],
    )?;
    main.commit(vec![main.change("trunk")?])?;
    let part = project.checkout("part", "/trunk/app")?;
    fs::create_dir(part.root.join("new"))?;
    for file in [
        "new/visible.txt",
        "new/hidden.secret",
        "new/My File1.bin",
        "data/hidden.secret",
    ] {
        fs::write(part.root.join(file), "keep")?;
    }
    let entries = part.status(false)?.entries;
    let list = |recursive| -> Result<Vec<Entry>> {
        let Reply::Status(status) = part.run(
            Operation::Status(StatusOptions {
                directory: Some(part.root.clone()),
                recursive,
                ..Default::default()
            }),
            vec![],
        )?
        else {
            bail!("No directory listing")
        };
        Ok(status.entries)
    };
    assert!(
        !list(false)?
            .iter()
            .any(|entry| entry.path.ends_with("kept.txt"))
    );
    let all = list(true)?;
    assert!(
        all.iter()
            .any(|entry| entry.path.ends_with("data/kept.txt"))
    );
    assert!(
        all.iter()
            .any(|entry| entry.path.ends_with("new/visible.txt"))
    );
    assert!(
        !all.iter()
            .any(|entry| entry.path.ends_with("hidden.secret"))
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry.path.ends_with("visible.txt"))
    );
    assert!(
        !entries
            .iter()
            .any(|entry| entry.path.ends_with("My File1.bin")
                || entry.path.ends_with("hidden.secret"))
    );
    let preview = Operation::Ignore {
        directory: part.root.clone(),
        pattern: "*.txt".into(),
        recursive: true,
        preview: true,
    };
    let Reply::Preview(paths) = part.run(preview, vec![])? else {
        bail!("Missing preview")
    };
    assert!(!paths.truncated);
    assert_eq!(paths.paths, vec![part.root.join("new/visible.txt")]);
    let result = part.run(Operation::Delete, vec![part.file("data", false)?]);
    assert!(result.is_err());
    assert_eq!(
        fs::read_to_string(part.root.join("data/hidden.secret"))?,
        "keep"
    );
    assert_eq!(
        fs::read_to_string(part.root.join("data/kept.txt"))?,
        "tracked"
    );
    Ok(())
}

#[test]
fn modified_properties_survive_stale_dialog_and_missing_file_stash() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("main", "")?;
    let file = "kept.txt";
    let path = copy.root.join(file);
    fs::write(&path, "data")?;
    copy.commit(vec![copy.change(file)?])?;
    let set = |old: Option<&str>, new: &str| Operation::SetProperty {
        name: "custom".into(),
        expected: old.map(|value| value.as_bytes().to_vec()),
        value: Some(new.as_bytes().to_vec()),
    };
    copy.run(set(None, "a"), vec![copy.file(file, false)?])?;
    let inspected = copy.file(file, false)?;
    copy.run(set(Some("a"), "b"), vec![inspected.clone()])?;
    assert!(copy.run(set(Some("a"), "c"), vec![inspected]).is_err());
    fs::remove_file(&path)?;
    assert!(copy.stash(vec![copy.change(file)?]).is_err());
    assert!(
        copy.run(
            Operation::Stage {
                renames: Vec::new()
            },
            vec![copy.change(file)?]
        )
        .is_err()
    );
    assert!(copy.commit(vec![copy.change(file)?]).is_err());
    assert!(!path.exists());
    fs::write(&path, "data")?;
    let Reply::Inspect { properties, .. } = copy.run(
        Operation::Inspect {
            path,
            remote: false,
        },
        vec![],
    )?
    else {
        bail!("Missing property")
    };
    assert_eq!(
        properties.get("custom").map(Vec::as_slice),
        Some(b"b".as_slice())
    );
    Ok(())
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "svn switch is only used to prepare an external working copy state in the synchronous fixture"
)]
fn switched_parent_prevents_restore_commit_and_stash() -> Result<()> {
    let project = Project::new()?;
    let main = project.checkout("main", "")?;
    fs::create_dir_all(main.root.join("trunk/lib"))?;
    fs::write(main.root.join("trunk/lib/file.txt"), "original")?;
    main.commit(main.status(false)?.entries)?;
    let destination = format!("{}/feature", project.url);
    main.run(
        Operation::Branch {
            source: format!("{}/trunk", project.url),
            destination: destination.clone(),
            revision: Revision::Head,
            message: "Feature".into(),
        },
        vec![],
    )?;
    let trunk = project.checkout("checkout", "/trunk")?;
    let executable = project
        .executable
        .parent()
        .context("No executable folder")?
        .join("svn/bin/svn.exe");
    let status = Command::new(executable)
        .args(["switch", "--non-interactive", "--config-dir"])
        .arg(project.directory.path().join("config"))
        .arg(format!("{destination}/lib"))
        .arg(trunk.root.join("lib"))
        .status()?;
    ensure!(status.success(), "Creating switched fixture");
    let path = trunk.root.join("lib/file.txt");
    fs::write(&path, "local")?;
    let entry = trunk.change("lib/file.txt")?;
    assert!(!entry.switched);
    assert!(
        trunk
            .run(
                Operation::PreviewRestore {
                    path: path.clone(),
                    revision: 1
                },
                vec![]
            )
            .is_err()
    );
    assert!(trunk.commit(vec![entry.clone()]).is_err());
    assert!(trunk.stash(vec![entry]).is_err());
    assert_eq!(fs::read_to_string(path)?, "local");
    Ok(())
}

#[test]
fn restart_cancel_identity_and_nested_selective_commit() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("日本語 WC", "")?;
    let file = "one/two/three/日本語@.txt";
    let path = copy.root.join(file);
    fs::create_dir_all(path.parent().context("Parent")?)?;
    fs::write(&path, b"original\r\ntext\r\n")?;
    fs::write(copy.root.join("one/two/other.txt"), "unrelated")?;
    assert_eq!(copy.diff(Comparison::Working(path.clone()))?.before, None);
    let entry = copy.change(file)?;
    fs::write(&path, b"another version\r\n")?;
    assert!(copy.commit(vec![entry]).is_err());
    copy.commit(vec![copy.change(file)?])?;
    assert_eq!(copy.change("one/two/other.txt")?.state, State::Unversioned);
    let job = Job::default();
    job.cancel()?;
    assert!(
        copy.backend
            .execute(
                copy.request(Operation::Status(StatusOptions::default())),
                &job
            )
            .is_err()
    );
    copy.backend.suspend();
    assert_eq!(copy.file(file, false)?.state, State::Normal);
    let mut request = copy.request(Operation::Status(StatusOptions {
        remote: true,
        ..Default::default()
    }));
    request.identity = Some(("old-uuid".into(), project.url.clone()));
    request.credentials = Some(Credentials::default());
    let failure = copy
        .backend
        .execute(request, &Job::default())
        .expect_err("wrong identity must fail");
    assert!(failure.to_string().contains("Repository changed"));
    fs::write(&path, b"after\r\n")?;
    let diff = copy.diff(Comparison::Working(path))?;
    assert_eq!(
        diff.before.as_deref(),
        Some(b"another version\r\n".as_slice())
    );
    Ok(())
}

#[test]
fn bulk_lock_and_unlock_validate_each_token_before_releasing() -> Result<()> {
    let project = Project::new()?;
    let own = project.checkout("own", "")?;
    let names = ["alpha.txt", "beta.txt"];
    for file in names {
        fs::write(own.root.join(file), "base")?;
    }
    own.commit(own.status(false)?.entries)?;
    let other = project.checkout("other", "")?;
    let files = |copy: &Copy<'_>, remote| {
        names
            .iter()
            .map(|name| copy.file(name, remote))
            .collect::<Result<Vec<_>>>()
    };
    let lock = Operation::Lock {
        comment: "Team".into(),
    };
    let release = Operation::Unlock(UnlockMode::Here);
    let force = Operation::Unlock(UnlockMode::Break);
    let Reply::LockTargets(unlocked) = own.run(
        Operation::LockTargets {
            paths: vec![own.root.clone(), own.root.join("beta.txt")],
            changes_only: false,
        },
        vec![],
    )?
    else {
        bail!("No lock candidates")
    };
    assert_eq!(unlocked.len(), 2);
    assert!(
        unlocked
            .iter()
            .all(|item| item.lock_state() == LockState::Free)
    );
    own.run(lock.clone(), unlocked)?;
    let Reply::LockTargets(locked) = other.run(
        Operation::LockTargets {
            paths: vec![other.root.clone()],
            changes_only: false,
        },
        vec![],
    )?
    else {
        bail!("No lock candidates")
    };
    assert_eq!(locked.len(), 2);
    let Reply::LockTargets(filtered) = other.run(
        Operation::LockTargets {
            paths: vec![other.root.join("alpha.txt")],
            changes_only: true,
        },
        vec![],
    )?
    else {
        bail!("No scoped lock candidates")
    };
    assert_eq!(filtered.len(), 1);
    assert_eq!(
        filtered.first().context("Scoped lock")?.path,
        other.root.join("alpha.txt")
    );
    assert!(
        locked
            .iter()
            .all(|item| item.lock_state() == LockState::Elsewhere)
    );
    let saved = files(&own, true)?;
    let changed = own.root.join("beta.txt");
    let timestamp = fs::metadata(&changed)?.modified()?;
    fs::write(&changed, "edit")?;
    fs::File::options()
        .write(true)
        .open(&changed)?
        .set_modified(timestamp)?;
    assert!(
        own.run(Operation::Unlock(UnlockMode::Unchanged), saved)
            .is_err()
    );
    assert!(
        files(&own, true)?
            .iter()
            .all(|entry| entry.lock_state() == LockState::Here)
    );
    fs::write(&changed, "base")?;
    let previous = files(&other, true)?;
    own.run(release, vec![own.file("beta.txt", true)?])?;
    own.run(lock.clone(), vec![own.file("beta.txt", false)?])?;
    assert!(other.run(force.clone(), previous).is_err());
    assert!(
        files(&own, true)?
            .iter()
            .all(|entry| entry.lock_state() == LockState::Here)
    );
    own.run(Operation::Unlock(UnlockMode::Unchanged), files(&own, true)?)?;
    assert!(
        files(&other, true)?
            .iter()
            .all(|entry| entry.lock_state() == LockState::Free)
    );
    own.run(lock, files(&own, false)?)?;
    other.run(force, files(&other, true)?)?;
    assert!(
        files(&own, true)?
            .iter()
            .all(|entry| entry.lock_state() == LockState::Broken)
    );
    Ok(())
}

#[test]
fn failed_discard_backup_requires_confirmation_for_unchanged_targets() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("copy", "")?;
    let path = copy.root.join("asset.bin");
    fs::write(&path, "base")?;
    copy.commit(copy.status(false)?.entries)?;
    fs::write(&path, "changes")?;
    let storage = project.directory.path().join("storage");
    fs::create_dir_all(&storage)?;
    fs::write(storage.join("stashes"), "blocked")?;
    let changes = copy.status(false)?.entries;
    assert!(copy.stash(changes.clone()).is_err());
    let Reply::DiscardBackupFailed {
        error,
        selection,
        fingerprint,
    } = copy.run(Operation::Revert { unlock: false }, changes)?
    else {
        bail!("Expected a backup warning");
    };
    assert!(!error.is_empty());
    assert_eq!(fs::read_to_string(&path)?, "changes");
    let retry = Operation::DiscardWithoutBackup {
        unlock: false,
        fingerprint,
    };
    fs::write(&path, "new contents")?;
    assert!(copy.run(retry, copy.status(false)?.entries).is_err());
    assert_eq!(fs::read_to_string(&path)?, "new contents");
    assert!(
        copy.run(Operation::Revert { unlock: false }, selection)
            .is_err()
    );
    let Reply::DiscardBackupFailed {
        selection,
        fingerprint,
        ..
    } = copy.run(
        Operation::Revert { unlock: false },
        copy.status(false)?.entries,
    )?
    else {
        bail!("Expected another backup warning");
    };
    copy.run(
        Operation::DiscardWithoutBackup {
            unlock: false,
            fingerprint,
        },
        selection,
    )?;
    assert_eq!(fs::read_to_string(&path)?, "base");
    assert!(copy.status(false)?.entries.is_empty());
    Ok(())
}

#[test]
fn release_after_stash_checks_local_tokens_before_touching_files() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("copy", "")?;
    let name = "lock.txt";
    let path = copy.root.join(name);
    fs::write(&path, "base")?;
    copy.commit(copy.status(false)?.entries)?;
    let other = project.checkout("other", "")?;
    let lock = Operation::Lock {
        comment: "review".into(),
    };
    copy.run(lock.clone(), vec![copy.file(name, false)?])?;
    fs::write(&path, "changes")?;
    let entry = copy.change(name)?;
    assert_eq!(entry.lock_state(), LockState::Unknown);
    copy.run(
        Operation::Stash(StashAction::Create {
            message: "first".into(),
            unlock: true,
        }),
        vec![entry],
    )?;
    assert_eq!(copy.file(name, true)?.lock_state(), LockState::Free);
    assert_eq!(fs::read_to_string(&path)?, "base");
    copy.run(lock.clone(), vec![copy.file(name, false)?])?;
    fs::write(&path, "keep me")?;
    let stale = copy.change(name)?;
    other.run(
        Operation::Unlock(UnlockMode::Break),
        vec![other.file(name, true)?],
    )?;
    other.run(lock, vec![other.file(name, false)?])?;
    assert!(
        copy.run(Operation::Revert { unlock: true }, vec![stale])
            .is_err()
    );
    assert_eq!(fs::read_to_string(path)?, "keep me");
    assert_eq!(other.file(name, true)?.lock_state(), LockState::Here);
    assert_eq!(copy.stashes()?.len(), 1);
    Ok(())
}

#[test]
fn incoming_locks_same_account_two_working_copies() -> Result<()> {
    let project = Project::new()?;
    let a = project.checkout("a", "")?;
    let file = "test.txt";
    fs::write(a.root.join(file), "base")?;
    a.commit(vec![a.change(file)?])?;
    let b = project.checkout("b", "")?;
    a.run(
        Operation::Lock {
            comment: "Editing".into(),
        },
        vec![a.file(file, false)?],
    )?;
    let local = a.file(file, true)?;
    let other = b.file(file, true)?;
    assert_eq!(local.lock_state(), LockState::Here);
    assert_eq!(other.lock_state(), LockState::Elsewhere);
    assert_eq!(a.file(file, false)?.lock_state(), LockState::Unknown);
    assert!(
        b.run(Operation::Unlock(UnlockMode::Here), vec![other.clone()])
            .is_err()
    );
    a.run(Operation::Unlock(UnlockMode::Here), vec![local])?;
    a.run(
        Operation::Lock {
            comment: "New owner".into(),
        },
        vec![a.file(file, false)?],
    )?;
    assert!(
        b.run(Operation::Unlock(UnlockMode::Break), vec![other])
            .is_err()
    );
    b.run(
        Operation::Unlock(UnlockMode::Break),
        vec![b.file(file, true)?],
    )?;
    assert_eq!(a.file(file, true)?.lock_state(), LockState::Broken);
    b.run(
        Operation::Lock {
            comment: "Other copy".into(),
        },
        vec![b.file(file, false)?],
    )?;
    assert_eq!(a.file(file, true)?.lock_state(), LockState::Stolen);
    fs::write(b.root.join(file), "changed")?;
    b.commit(vec![b.change(file)?])?;
    assert!(a.status(true)?.incoming);
    a.update(Revision::Head)?;
    assert_eq!(fs::read_to_string(a.root.join(file))?, "changed");
    assert!(!a.status(true)?.incoming);
    Ok(())
}

#[test]
fn log_blame_restore_hunks_and_properties() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("history", "")?;
    let file = "folder @/text.txt";
    let path = copy.root.join(file);
    let directory = path.parent().context("No parent")?.to_owned();
    fs::create_dir(&directory)?;
    fs::write(&path, "a\nb\nc\n")?;
    copy.commit(vec![copy.change(file)?])?;
    copy.update(Revision::Head)?;
    fs::write(&path, "A\nb\nC\n")?;
    let small = Operation::Diff {
        comparison: Comparison::Working(path.clone()),
        limit: 2,
    };
    assert!(matches!(copy.run(small, vec![])?, Reply::DiffTooLarge));
    let untracked = copy.root.join("untracked.txt");
    fs::write(&untracked, "oversized")?;
    assert!(matches!(
        copy.run(
            Operation::Diff {
                comparison: Comparison::Working(untracked),
                limit: 2,
            },
            Vec::new()
        )?,
        Reply::DiffTooLarge
    ));
    let diff = copy.diff(Comparison::Working(path.clone()))?;
    let Reply::Undo {
        path: target,
        expected,
        restore,
    } = copy.run(
        Operation::RevertHunk {
            path: path.clone(),
            hunk: TextHunk {
                base: 4..6,
                working: 4..6,
            },
            expected: diff.after.context("New text")?,
            base: diff.before.context("Old text")?,
        },
        vec![],
    )?
    else {
        bail!("Expected undo")
    };
    assert_eq!(fs::read_to_string(&path)?, "A\nb\nc\n");
    copy.run(
        Operation::UndoHunk {
            path: target,
            expected,
            restore,
        },
        vec![],
    )?;
    assert_eq!(fs::read_to_string(&path)?, "A\nb\nC\n");
    copy.run(
        Operation::SetProperty {
            name: "custom".into(),
            expected: None,
            value: Some(b"prop value".to_vec()),
        },
        vec![copy.file(file, false)?],
    )?;
    assert!(copy.change(file)?.properties.changed());
    fs::write(directory.join("later.txt"), "test")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    let Reply::Log { entries, .. } = copy.run(
        Operation::Log {
            path: Some(path.clone()),
            start: Revision::Head,
            limit: 10,
        },
        vec![],
    )?
    else {
        bail!("No log")
    };
    assert_eq!(entries.len(), 2);
    let log_path = entries
        .first()
        .context("Missing log entries")?
        .paths
        .iter()
        .find(|path| path.path.ends_with("/text.txt"))
        .context("No path in log")?;
    assert_eq!(
        local_log_path(&copy.status(false)?.info, &log_path.path),
        Some(path.clone())
    );
    let historical = copy.diff(Comparison::Historical {
        path: log_path.clone(),
        revision: 2,
    })?;
    assert_eq!(historical.before.as_deref(), Some(b"a\nb\nc\n".as_slice()));
    assert_eq!(historical.after.as_deref(), Some(b"A\nb\nC\n".as_slice()));
    assert_eq!(
        historical.new_properties.get("custom").map(Vec::as_slice),
        Some(b"prop value".as_slice())
    );
    let Reply::Blame(lines) = copy.run(Operation::Blame(path.clone()), vec![])? else {
        bail!("No blame")
    };
    assert_eq!(
        lines.iter().map(|line| line.revision).collect::<Vec<_>>(),
        vec![2, 1, 2]
    );
    for (target, revision) in [(directory.clone(), 0), (directory.join("later.txt"), 1)] {
        assert!(
            copy.run(
                Operation::PreviewRestore {
                    path: target,
                    revision
                },
                vec![]
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(directory.join("later.txt"))?, "test");
    }
    let preview = Operation::PreviewRestore {
        path: directory.clone(),
        revision: 1,
    };
    let Reply::Restore(plan) = copy.run(preview.clone(), vec![])? else {
        bail!("Expected preview")
    };
    assert_eq!(plan.removals, vec![directory.join("later.txt")]);
    fs::write(&path, "edited")?;
    assert!(copy.run(Operation::Restore(plan), vec![]).is_err());
    assert_eq!(fs::read_to_string(&path)?, "edited");
    let Reply::Restore(plan) = copy.run(preview, vec![])? else {
        bail!("Expected preview")
    };
    copy.run(Operation::Restore(plan), vec![])?;
    assert_eq!(fs::read_to_string(&path)?, "a\nb\nc\n");
    assert!(!directory.join("later.txt").exists());
    assert_eq!(copy.file(file, false)?.revision, 2);
    assert_eq!(copy.stashes()?.len(), 1);
    Ok(())
}

#[test]
fn folder_ignore_diff_tracks_working_copy_and_log() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("wc", "")?;
    let directory = copy.root.join("Game");
    fs::create_dir(&directory)?;
    let child = directory.join("readme");
    fs::write(&child, "first")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    let original = b"*.sln\nIntermediate\nSaved\nBinaries\n".to_vec();
    let revised = b"*.sln\nBinaries\nIntermediate\nSaved\n".to_vec();
    let set = |path: &str, expected, value| {
        copy.run(
            Operation::SetProperty {
                name: "svn:ignore".into(),
                expected,
                value,
            },
            vec![copy.file(path, false)?],
        )
    };
    set("Game", None, Some(original.clone()))?;
    copy.commit(vec![copy.change("Game")?])?;
    copy.update(Revision::Head)?;
    set("Game", Some(original.clone()), Some(revised.clone()))?;
    set("", None, Some(original.clone()))?;
    fs::write(&child, "second")?;
    let entry = copy.change("Game")?;
    assert!(entry.directory && entry.properties.changed());
    let working = copy.diff(Comparison::Working(directory))?;
    assert!(working.before.is_none() && working.after.is_none());
    assert_eq!(working.old_properties.get("svn:ignore"), Some(&original));
    assert_eq!(working.new_properties.get("svn:ignore"), Some(&revised));
    let root = copy.diff(Comparison::Working(copy.root.clone()))?;
    assert!(root.old_properties.is_empty());
    assert_eq!(root.new_properties.get("svn:ignore"), Some(&original));
    copy.commit(copy.status(false)?.entries)?;
    let Reply::Log { entries, .. } = copy.run(
        Operation::Log {
            path: None,
            start: Revision::Head,
            limit: 1,
        },
        vec![],
    )?
    else {
        bail!("No log")
    };
    let entry = entries.first().context("Missing revision")?;
    for (name, expected) in [("/Game", working), ("/", root)] {
        let path = entry
            .paths
            .iter()
            .find(|path| path.path == name)
            .with_context(|| format!("Missing directory modification for {name}"))?;
        assert!(path.directory);
        let historical = copy.diff(Comparison::Historical {
            path: path.clone(),
            revision: entry.revision,
        })?;
        assert!(historical.before.is_none() && historical.after.is_none());
        assert_eq!(historical.old_properties, expected.old_properties);
        assert_eq!(historical.new_properties, expected.new_properties);
    }
    Ok(())
}

#[test]
fn compare_history_with_folder_properties_and_a_deleted_local_file() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("comparisons", "")?;
    let folder = copy.root.join("folder @");
    let file = "folder @/old.txt";
    let path = copy.root.join(file);
    fs::create_dir(&folder)?;
    fs::write(&path, "original")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    copy.run(
        Operation::SetProperty {
            name: "custom".into(),
            expected: None,
            value: Some(b"local value".to_vec()),
        },
        vec![copy.file("folder @", false)?],
    )?;
    let folder_diff = copy.diff(Comparison::Revisions {
        path: folder,
        directory: true,
        from: 1,
        to: None,
    })?;
    assert!(folder_diff.before.is_none() && folder_diff.after.is_none());
    assert!(folder_diff.old_properties.is_empty());
    assert_eq!(
        folder_diff.new_properties.get("custom").map(Vec::as_slice),
        Some(b"local value".as_slice())
    );
    fs::remove_file(&path)?;
    copy.commit(vec![copy.change(file)?])?;
    let comparison = Comparison::Revisions {
        path: path.clone(),
        directory: false,
        from: 1,
        to: None,
    };
    let absent = copy.diff(comparison.clone())?;
    assert_eq!(absent.before.as_deref(), Some(b"original".as_slice()));
    assert!(absent.after.is_none());
    fs::write(&path, "recreated")?;
    let recreated = copy.diff(comparison)?;
    assert_eq!(recreated.before.as_deref(), Some(b"original".as_slice()));
    assert_eq!(recreated.after.as_deref(), Some(b"recreated".as_slice()));
    assert!(recreated.new_properties.is_empty());
    Ok(())
}

#[test]
fn recursive_ignore_preview_limits_matches_and_skips_matched_subtrees() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("copy", "")?;
    let folder = copy.root.join("matches.tmp");
    fs::create_dir(&folder)?;
    for number in 0..52 {
        fs::write(folder.join(format!("{number}.tmp")), "data")?;
    }
    let preview = || -> Result<IgnorePreview> {
        let Reply::Preview(preview) = copy.run(
            Operation::Ignore {
                directory: copy.root.clone(),
                pattern: "*.tmp".into(),
                recursive: true,
                preview: true,
            },
            vec![],
        )?
        else {
            bail!("No ignore preview")
        };
        Ok(preview)
    };
    let first = preview()?;
    assert_eq!(first.paths, vec![folder.clone()]);
    assert!(!first.truncated && !first.skipped);
    fs::rename(folder, copy.root.join("other"))?;
    let second = preview()?;
    assert!(second.truncated && !second.skipped);
    assert_eq!(second.paths.len(), 50);
    assert_eq!(copy.status(false)?.entries.len(), 53);
    Ok(())
}

#[test]
fn stale_selection_and_literal_brackets_do_not_ignore_neighbors() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("copy", "")?;
    for name in ["[ab].txt", "a.txt", "b.txt"] {
        fs::write(copy.root.join(name), "mine")?;
    }
    let ignore = |preview| Operation::Ignore {
        directory: copy.root.clone(),
        pattern: "[[]ab].txt".into(),
        recursive: false,
        preview,
    };
    let old = copy.change("[ab].txt")?;
    let Reply::Preview(matches) = copy.run(ignore(true), vec![])? else {
        bail!("No preview")
    };
    assert_eq!(matches.paths, vec![old.path.clone()]);
    copy.run(ignore(false), vec![])?;
    assert!(copy.commit(vec![old]).is_err());
    assert!(copy.change("a.txt").is_ok());
    assert!(copy.change("b.txt").is_ok());
    assert!(copy.change("[ab].txt").is_err());
    Ok(())
}

#[test]
fn stash_and_restore_scheduled_tree_and_move() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("copy", "")?;
    fs::create_dir_all(copy.root.join("removed/sub"))?;
    fs::write(copy.root.join("removed/sub/file.txt"), "removed")?;
    fs::write(copy.root.join("before.txt"), "move")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    copy.run(Operation::Delete, vec![copy.file("removed", false)?])?;
    copy.run(
        Operation::Rename {
            name: "after.txt".into(),
        },
        vec![copy.file("before.txt", false)?],
    )?;
    fs::write(copy.root.join("after.txt"), "moved and edited")?;
    let changes = copy.status(false)?.entries;
    assert_eq!(copy.change("after.txt")?.content_matches_base, Some(false));
    assert_eq!(copy.change("before.txt")?.content_matches_base, Some(false));
    let id = copy
        .stash(changes.clone())
        .with_context(|| format!("Scheduling {changes:#?}"))?;
    let remaining = copy.status(false)?.entries;
    assert!(remaining.is_empty(), "{remaining:#?}");
    assert_eq!(fs::read_to_string(copy.root.join("before.txt"))?, "move");
    assert_eq!(
        fs::read_to_string(copy.root.join("removed/sub/file.txt"))?,
        "removed"
    );
    copy.run(
        Operation::Stash(StashAction::Apply {
            id,
            paths: Vec::new(),
            copy_sources: Default::default(),
            remove_after: true,
        }),
        vec![],
    )?;
    assert!(copy.stashes()?.is_empty());
    assert!(!copy.root.join("removed").exists());
    assert_eq!(
        fs::read_to_string(copy.root.join("after.txt"))?,
        "moved and edited"
    );
    assert_eq!(
        copy.change("after.txt")?.moved_from,
        Some(copy.root.join("before.txt"))
    );
    Ok(())
}

#[test]
fn applying_a_stash_resumes_an_edited_move_and_preserves_the_changelist() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("copy", "")?;
    let source = "before.txt";
    let destination = "after.txt";
    fs::write(copy.root.join(source), "original")?;
    copy.commit(copy.status(false)?.entries)?;
    let rename = || {
        copy.run(
            Operation::Rename {
                name: destination.into(),
            },
            vec![copy.file(source, false)?],
        )
    };
    rename()?;
    let path = copy.root.join(destination);
    fs::write(&path, "edited")?;
    copy.run(
        Operation::Changelist {
            name: Some("review".into()),
        },
        vec![copy.change(destination)?],
    )?;
    let id = copy.stash(copy.status(false)?.entries)?;
    rename()?;
    let apply = || {
        copy.run(
            Operation::Stash(StashAction::Apply {
                id: id.clone(),
                paths: Vec::new(),
                copy_sources: Default::default(),
                remove_after: true,
            }),
            vec![],
        )
    };
    fs::write(&path, "independent changes")?;
    assert!(apply().is_err());
    assert_eq!(fs::read_to_string(&path)?, "independent changes");
    fs::write(&path, "original")?;
    apply()?;
    assert_eq!(fs::read_to_string(&path)?, "edited");
    assert_eq!(copy.change(destination)?.changelist, "review");
    assert!(copy.stashes()?.is_empty());
    Ok(())
}

#[test]
fn applying_only_valid_stashed_items_survives_an_unrelated_damaged_blob() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("copy", "")?;
    let valid = copy.root.join("valid");
    let damaged = copy.root.join("damaged");
    fs::write(&valid, "a")?;
    fs::write(&damaged, "b")?;
    copy.commit(copy.status(false)?.entries)?;
    fs::write(&valid, "recover")?;
    fs::write(&damaged, "do not recover")?;
    let id = copy.stash(copy.status(false)?.entries)?;
    let storage = project.directory.path().join("storage/stashes");
    let directory = fs::read_dir(storage)?
        .next()
        .context("Stash directory")??
        .path()
        .join(&id);
    let mut found = false;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if fs::read(entry.path())? == b"do not recover" {
            fs::write(entry.path(), b"damaged data")?;
            found = true;
        }
    }
    ensure!(found, "Missing data for second file");
    let apply = |paths| {
        copy.run(
            Operation::Stash(StashAction::Apply {
                id: id.clone(),
                paths,
                copy_sources: Default::default(),
                remove_after: true,
            }),
            vec![],
        )
    };
    assert!(apply(Vec::new()).is_err());
    assert_eq!(fs::read_to_string(&valid)?, "a");
    apply(vec![PathBuf::from("valid")])?;
    assert_eq!(fs::read_to_string(&valid)?, "recover");
    assert_eq!(fs::read_to_string(&damaged)?, "b");
    assert_eq!(copy.stashes()?.len(), 1);
    Ok(())
}

#[test]
fn stash_directory_deletion_preserves_missing_child_property_edits() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("copy", "")?;
    let file = "removed/child.txt";
    let path = copy.root.join(file);
    fs::create_dir(copy.root.join("removed"))?;
    fs::write(&path, "saved")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.run(Operation::Delete, vec![copy.file("removed", false)?])?;
    let id = copy.stash(copy.status(false)?.entries)?;
    copy.run(
        Operation::SetProperty {
            name: "custom".into(),
            expected: None,
            value: Some(b"keep".to_vec()),
        },
        vec![copy.file(file, false)?],
    )?;
    fs::remove_file(&path)?;
    for paths in [Vec::new(), vec![PathBuf::from("removed")]] {
        let result = copy.run(
            Operation::Stash(StashAction::Apply {
                id: id.clone(),
                paths,
                copy_sources: Default::default(),
                remove_after: true,
            }),
            vec![],
        );
        ensure!(result.is_err(), "Applied an unsafe directory delete");
        assert!(copy.root.join("removed").is_dir());
        assert_eq!(copy.change(file)?.state, State::Missing);
        assert_eq!(copy.stashes()?.len(), 1);
    }
    fs::write(&path, "saved")?;
    let Reply::Inspect { properties, .. } = copy.run(
        Operation::Inspect {
            path,
            remote: false,
        },
        vec![],
    )?
    else {
        bail!("Missing inspection after conflict")
    };
    assert_eq!(
        properties.get("custom").map(Vec::as_slice),
        Some(b"keep".as_slice())
    );
    Ok(())
}

#[test]
fn stash_conflicted_parent_does_not_add_children_to_an_unrelated_folder() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("copy", "")?;
    fs::create_dir(copy.root.join("new"))?;
    fs::write(copy.root.join("new/child.txt"), "mine")?;
    copy.run(
        Operation::Stage { renames: vec![] },
        copy.status(false)?.entries,
    )?;
    let id = copy.stash(copy.status(false)?.entries)?;
    assert!(!copy.root.join("new").exists());
    fs::create_dir(copy.root.join("new"))?;
    fs::write(copy.root.join("new/other.txt"), "unrelated")?;
    copy.commit(copy.status(false)?.entries)?;
    let partial = Operation::Stash(StashAction::Apply {
        id: id.clone(),
        paths: vec![PathBuf::from("new/child.txt")],
        copy_sources: Default::default(),
        remove_after: true,
    });
    assert!(copy.run(partial, vec![]).is_err());
    assert!(!copy.root.join("new/child.txt").exists());
    let apply = Operation::Stash(StashAction::Apply {
        id: id.clone(),
        paths: Vec::new(),
        copy_sources: Default::default(),
        remove_after: true,
    });
    assert!(copy.run(apply, vec![]).is_err());
    assert!(!copy.root.join("new/child.txt").exists());
    assert_eq!(
        fs::read_to_string(copy.root.join("new/other.txt"))?,
        "unrelated"
    );
    assert!(copy.status(false)?.entries.is_empty());
    assert!(copy.stashes()?.iter().any(|entry| entry.id == id));
    Ok(())
}

#[allow(
    clippy::disallowed_methods,
    reason = "svn add creates a replacement without copy history in an isolated working copy"
)]
fn plain_replacement(copy: &Copy<'_>, name: &str) -> Result<PathBuf> {
    let project = copy.project;
    let file = copy.root.join(name);
    fs::write(&file, "original")?;
    copy.commit(vec![copy.change(name)?])?;
    copy.run(Operation::Delete, vec![copy.file(name, false)?])?;
    fs::write(&file, "replacement")?;
    let executable = project
        .executable
        .parent()
        .context("No worker")?
        .join("svn/bin/svn.exe");
    let status = Command::new(executable)
        .args(["add", "--non-interactive", "--config-dir"])
        .arg(project.directory.path().join("config"))
        .arg(&file)
        .status()?;
    ensure!(status.success(), "Creating a replacement");
    copy.run(
        Operation::SetProperty {
            name: "custom".into(),
            expected: None,
            value: Some(b"preserved".to_vec()),
        },
        vec![copy.change(name)?],
    )?;
    Ok(file)
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "Create a file replacing a directory in the isolated fixture"
)]
fn replacement_of_directory_is_rejected_without_changing_scheduling() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("wc", "")?;
    let file = copy.root.join("folder");
    fs::create_dir(&file)?;
    copy.commit(copy.status(false)?.entries)?;
    copy.run(Operation::Delete, vec![copy.file("folder", false)?])?;
    fs::write(&file, "replacement")?;
    let status = Command::new(
        project
            .executable
            .parent()
            .context("Worker")?
            .join("svn/bin/svn.exe"),
    )
    .args(["add", "--non-interactive", "--config-dir"])
    .arg(project.directory.path().join("config"))
    .arg(&file)
    .status()?;
    ensure!(status.success(), "Creating a replacement");
    copy.run(
        Operation::SetProperty {
            name: "custom".into(),
            expected: None,
            value: Some(b"keep".to_vec()),
        },
        vec![copy.change("folder")?],
    )?;
    let replacement = copy.change("folder")?;
    assert_eq!(replacement.state, State::Replaced);
    assert!(
        copy.run(
            Operation::Stash(StashAction::Preview),
            vec![replacement.clone()]
        )
        .is_err()
    );
    assert!(copy.stash(vec![replacement.clone()]).is_err());
    assert!(
        copy.run(Operation::Unstage, vec![replacement.clone()])
            .is_err()
    );
    let Reply::Inspect { entry, properties } = copy.run(
        Operation::Inspect {
            path: file.clone(),
            remote: false,
        },
        vec![],
    )?
    else {
        bail!("No status")
    };
    assert_eq!(entry, replacement);
    assert_eq!(properties.get("custom"), Some(&b"keep".to_vec()));
    assert_eq!(fs::read_to_string(file)?, "replacement");
    Ok(())
}

#[test]
fn unstage_replacement_and_recover_interrupted_stash() -> Result<()> {
    use sha2::{Digest as _, Sha256};
    let project = Project::new()?;
    let copy = project.checkout("copy", "")?;
    let file = plain_replacement(&copy, "a.txt")?;
    copy.run(Operation::Unstage, vec![copy.change("a.txt")?])?;
    assert_eq!(copy.change("a.txt")?.state, State::Modified);
    assert_eq!(fs::read_to_string(&file)?, "replacement");
    let stashes = copy.stashes()?;
    let stash = stashes.first().context("Missing backup")?;
    assert!(!stash.manual);
    assert_eq!(
        stash.items.first().context("Missing replacement")?.state,
        State::Modified
    );

    // Recreate the durable snapshot from just before metadata-only revert.
    let storage = project.directory.path().join("storage/stashes");
    let manifest = fs::read_dir(storage)?
        .next()
        .context("Stash directory")??
        .path()
        .join(&stash.id)
        .join("manifest");
    let contents = fs::read(&manifest)?;
    let mut data: serde_json::Value =
        serde_json::from_slice(contents.get(65..).context("Manifest data")?)?;
    *data
        .pointer_mut("/records/0/item/state")
        .context("Stored state")? = serde_json::json!("Replaced");
    *data.pointer_mut("/records/0/base").context("Stored BASE")? = serde_json::Value::Null;
    let json = serde_json::to_string(&data)?;
    fs::write(
        &manifest,
        format!("{:x}\n{json}", Sha256::digest(json.as_bytes())),
    )?;
    let apply = || {
        copy.run(
            Operation::Stash(StashAction::Apply {
                id: stash.id.clone(),
                paths: Vec::new(),
                copy_sources: Default::default(),
                remove_after: true,
            }),
            vec![],
        )
    };
    fs::write(&file, "independent edit")?;
    assert!(apply().is_err());
    assert_eq!(fs::read_to_string(&file)?, "independent edit");
    fs::write(&file, "replacement")?;
    apply()?;
    assert_eq!(copy.change("a.txt")?.state, State::Replaced);
    let Reply::Inspect { properties, .. } = copy.run(
        Operation::Inspect {
            path: file,
            remote: false,
        },
        vec![],
    )?
    else {
        bail!("Missing inspection")
    };
    assert_eq!(
        properties.get("custom").map(Vec::as_slice),
        Some(b"preserved".as_slice())
    );
    Ok(())
}

#[test]
fn stash_a_plain_replacement_as_a_local_change() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("copy", "")?;
    let file = plain_replacement(&copy, "a.txt")?;
    let second = plain_replacement(&copy, "b.txt")?;
    let change = copy.change("a.txt")?;
    assert_eq!(change.state, State::Replaced);
    assert!(!change.copied);
    let preview = copy.diff(Comparison::Working(file.clone()))?;
    assert_eq!(preview.after.as_deref(), Some(b"replacement".as_slice()));
    let id = copy.stash(vec![change, copy.change("b.txt")?])?;
    assert_eq!(fs::read_to_string(&file)?, "original");
    assert_eq!(fs::read_to_string(&second)?, "original");
    copy.run(
        Operation::Stash(StashAction::Apply {
            id,
            paths: vec![],
            copy_sources: Default::default(),
            remove_after: false,
        }),
        vec![],
    )?;
    assert_eq!(fs::read_to_string(&file)?, "replacement");
    assert_eq!(fs::read_to_string(&second)?, "replacement");
    assert_eq!(copy.change("a.txt")?.state, State::Modified);
    let Reply::Inspect { properties, .. } = copy.run(
        Operation::Inspect {
            path: second,
            remote: false,
        },
        vec![],
    )?
    else {
        bail!("Missing inspection")
    };
    assert_eq!(
        properties.get("custom").map(Vec::as_slice),
        Some(b"preserved".as_slice())
    );
    Ok(())
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "svn copy creates a scheduled replacement in a temporary working copy"
)]
fn applying_a_missing_file_keeps_identical_replacement_and_its_history() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("copy", "")?;
    let file = copy.root.join("original.txt");
    let other = copy.root.join("another.txt");
    fs::write(&file, "same")?;
    fs::write(&other, "different copy source")?;
    copy.commit(copy.status(false)?.entries)?;
    fs::remove_file(&file)?;
    let id = copy.stash(vec![copy.change("original.txt")?])?;
    copy.run(Operation::Delete, vec![copy.file("original.txt", false)?])?;
    let executable = project
        .executable
        .parent()
        .context("No worker")?
        .join("svn/bin/svn.exe");
    let status = Command::new(executable)
        .args(["copy", "--non-interactive", "--config-dir"])
        .arg(project.directory.path().join("config"))
        .arg(&other)
        .arg(&file)
        .status()?;
    ensure!(status.success(), "Creating a replacement");
    fs::write(&file, "same")?;
    assert_eq!(copy.change("original.txt")?.state, State::Replaced);
    let apply = Operation::Stash(StashAction::Apply {
        id: id.clone(),
        paths: Vec::new(),
        copy_sources: Default::default(),
        remove_after: true,
    });
    assert!(copy.run(apply, vec![]).is_err());
    assert_eq!(fs::read_to_string(&file)?, "same");
    let replacement = copy.change("original.txt")?;
    assert_eq!(replacement.state, State::Replaced);
    assert!(replacement.copied);
    assert!(copy.stash(vec![replacement]).is_err());
    assert!(copy.stashes()?.iter().any(|entry| entry.id == id));
    fs::write(&file, "replacement")?;
    copy.commit(vec![copy.change("original.txt")?])?;
    let Reply::Log { entries: log, .. } = copy.run(
        Operation::Log {
            path: None,
            start: Revision::Head,
            limit: 1,
        },
        Vec::new(),
    )?
    else {
        bail!("Missing log")
    };
    let revision = log.first().context("No replacement revision")?;
    let change = revision
        .paths
        .iter()
        .find(|path| path.path.ends_with("original.txt"))
        .context("No replaced file")?;
    assert_eq!(change.action, 'R');
    assert!(change.copy_from.is_some());
    let diff = copy.diff(Comparison::Historical {
        path: change.clone(),
        revision: revision.revision,
    })?;
    assert_eq!(diff.before.as_deref(), Some(&b"same"[..]));
    assert_eq!(diff.after.as_deref(), Some(&b"replacement"[..]));
    Ok(())
}

#[test]
fn stash_partial_conflict_and_versioned_collision() -> Result<()> {
    let project = Project::new()?;
    let a = project.checkout("a", "")?;
    let b = project.checkout("b", "")?;
    let file = "added.txt";
    let other = "second.txt";
    fs::write(a.root.join(file), "mine")?;
    fs::write(a.root.join(other), "second")?;
    let id = a.stash(a.status(false)?.entries)?;
    assert!(!a.root.join(file).exists());
    let apply = |paths| {
        Operation::Stash(StashAction::Apply {
            id: id.clone(),
            paths,
            copy_sources: Default::default(),
            remove_after: true,
        })
    };
    a.run(apply(vec![other.into()]), vec![])?;
    assert_eq!(fs::read_to_string(a.root.join(other))?, "second");
    assert_eq!(a.stashes()?.len(), 1);
    fs::write(b.root.join(file), "server")?;
    b.commit(vec![b.change(file)?])?;
    a.update(Revision::Head)?;
    fs::remove_file(a.root.join(file))?;
    assert_eq!(a.change(file)?.state, State::Missing);
    assert!(a.run(apply(Vec::new()), vec![]).is_err());
    assert_eq!(a.stashes()?.len(), 1);
    assert!(!a.root.join(file).exists());
    let export = project.directory.path().join("exported");
    a.run(
        Operation::Stash(StashAction::Export {
            id,
            destination: export.clone(),
        }),
        vec![],
    )?;
    b.run(
        Operation::Stash(StashAction::Import { source: export }),
        vec![],
    )?;
    let imported = b.stashes()?;
    assert_eq!(imported.len(), 1);
    assert_eq!(
        imported
            .first()
            .context("Missing imported record")?
            .items
            .len(),
        2
    );
    Ok(())
}

#[test]
fn move_properties_are_combined_only_if_both_edits_survive() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("properties", "")?;
    let set = |name: &str, key: &str, before: Option<&str>, after: Option<&str>| -> Result<()> {
        copy.run(
            Operation::SetProperty {
                name: key.into(),
                expected: before.map(|value| value.as_bytes().to_vec()),
                value: after.map(|value| value.as_bytes().to_vec()),
            },
            vec![copy.file(name, false)?],
        )?;
        Ok(())
    };
    let old = copy.root.join("before");
    let new = copy.root.join("after");
    fs::write(&old, "base")?;
    copy.commit(vec![copy.change("before")?])?;
    set("before", "remove", None, Some("base"))?;
    set("before", "keep", None, Some("base"))?;
    copy.commit(vec![copy.change("before")?])?;
    set("before", "remove", Some("base"), None)?;
    set("before", "source", None, Some("from"))?;
    fs::rename(&old, &new)?;
    copy.run(
        Operation::Stage { renames: vec![] },
        vec![copy.change("after")?],
    )?;
    set("after", "destination", None, Some("to"))?;
    set("after", "source", None, Some("different"))?;
    fs::write(copy.root.join("extra"), "do not add on failure")?;
    let plan = || -> Result<(Vec<Entry>, Vec<RenamePair>)> {
        let selection = copy.status(false)?.entries;
        let Reply::Candidates(pairs) = copy.run(
            Operation::RenameCandidates { staging: true },
            selection.clone(),
        )?
        else {
            bail!("Missing candidates")
        };
        assert_eq!(pairs.len(), 1);
        assert!(
            pairs
                .first()
                .is_some_and(|pair| pair.exact() && pair.recommended)
        );
        Ok((selection, pairs))
    };
    let (selection, renames) = plan()?;
    let error = copy
        .run(Operation::Stage { renames }, selection)
        .expect_err("Lost conflicting property");
    assert!(
        error.to_string().contains("Conflicting property source"),
        "{error:#}"
    );
    assert_eq!(copy.change("extra")?.state, State::Unversioned);
    set("after", "source", Some("different"), None)?;
    set("after", "remove", None, Some("base"))?;
    let (selection, renames) = plan()?;
    assert!(copy.run(Operation::Stage { renames }, selection).is_err());
    set("after", "remove", Some("base"), None)?;
    let (selection, renames) = plan()?;
    set("after", "destination", Some("to"), Some("revised"))?;
    assert!(copy.run(Operation::Stage { renames }, selection).is_err());
    assert_eq!(copy.change("extra")?.state, State::Unversioned);
    let (selection, renames) = plan()?;
    copy.run(
        Operation::Commit(CommitOptions {
            renames,
            message: "Preserve both sides".into(),
            ..Default::default()
        }),
        selection,
    )?;
    let second = project.checkout("verify", "")?;
    let Reply::Inspect { properties, .. } = second.run(
        Operation::Inspect {
            path: second.root.join("after"),
            remote: false,
        },
        vec![],
    )?
    else {
        bail!("No properties")
    };
    assert_eq!(
        properties.get("source").map(Vec::as_slice),
        Some(b"from".as_slice())
    );
    assert_eq!(
        properties.get("destination").map(Vec::as_slice),
        Some(b"revised".as_slice())
    );
    assert_eq!(
        properties.get("keep").map(Vec::as_slice),
        Some(b"base".as_slice())
    );
    assert!(!properties.contains_key("remove"));
    Ok(())
}

#[test]
fn move_candidates_are_unique_and_prioritize_similar_matching_names() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("choices", "")?;
    for name in ["a", "b"] {
        fs::write(copy.root.join(name), "duplicate")?;
    }
    fs::create_dir(copy.root.join("old"))?;
    fs::write(copy.root.join("old/same.txt"), "one\ntwo\nthree\nfour\n")?;
    copy.commit(copy.status(false)?.entries)?;
    for name in ["a", "b", "old/same.txt"] {
        fs::remove_file(copy.root.join(name))?;
    }
    fs::write(copy.root.join("c"), "duplicate")?;
    fs::write(copy.root.join("same.txt"), "one\ntwo\nthree\nedit\n")?;
    fs::write(copy.root.join("different.txt"), "two\none\nthree\nfour\n")?;
    let selection = copy.status(false)?.entries;
    for staging in [false, true] {
        let Reply::Candidates(pairs) =
            copy.run(Operation::RenameCandidates { staging }, selection.clone())?
        else {
            bail!("Missing candidates")
        };
        let [first, second, matching, similar] = pairs.as_slice() else {
            bail!("Unexpected candidates {pairs:?}")
        };
        assert!(first.exact() && second.exact());
        assert!(!first.recommended && !second.recommended);
        assert!(matching.same_name() && !matching.recommended);
        assert_eq!(matching.similarity, 75);
        assert_eq!(similar.similarity, 100);
        assert!(!similar.exact());
        assert_eq!(similar.recommended, !staging);
        assert!(
            copy.run(
                Operation::Stage {
                    renames: vec![first.clone(), second.clone()]
                },
                selection.clone()
            )
            .is_err()
        );
    }
    Ok(())
}

#[test]
fn automatic_scheduling_rechecks_other_matches() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("fresh-move", "")?;
    let source = copy.root.join("before.txt");
    let destination = copy.root.join("after.txt");
    fs::write(&source, "same\n")?;
    copy.commit(copy.status(false)?.entries)?;
    fs::rename(&source, &destination)?;
    let selection = copy.status(false)?.entries;
    let Reply::Candidates(pairs) = copy.run(
        Operation::RenameCandidates { staging: true },
        selection.clone(),
    )?
    else {
        bail!("Expected a move")
    };
    assert!(matches!(pairs.as_slice(), [pair] if pair.recommended && pair.exact()));
    let automatic = Operation::StageExactMoves { renames: pairs };
    fs::create_dir(copy.root.join("new"))?;
    let duplicate = copy.root.join("new/another.txt");
    fs::write(&duplicate, "same\n")?;
    assert!(copy.run(automatic.clone(), selection.clone()).is_err());
    assert_eq!(copy.change("before.txt")?.state, State::Missing);
    assert_eq!(copy.change("after.txt")?.state, State::Unversioned);
    fs::write(duplicate, "different\n")?;
    copy.run(automatic, selection)?;
    assert_eq!(copy.change("after.txt")?.moved_from.as_ref(), Some(&source));
    Ok(())
}

#[test]
fn numeric_update_detects_oversized_local_changes_before_backup() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("size", "")?;
    let path = copy.root.join("large.bin");
    fs::write(&path, "base")?;
    copy.commit(copy.status(false)?.entries)?;
    fs::OpenOptions::new()
        .write(true)
        .open(&path)?
        .set_len(512 * 1024 * 1024 + 1)?;
    let error = copy
        .run(Operation::PreviewUpdate { revision: 1 }, vec![])
        .expect_err("oversized backup");
    assert!(error.to_string().contains("512 MiB"), "{error:#}");
    assert!(copy.stashes()?.is_empty());
    Ok(())
}

#[test]
fn detects_edited_renames_validates_hashes_and_preserves_added_properties() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("moves", "")?;
    let old = copy.root.join("original.txt");
    let new = copy.root.join("renamed.txt");
    let contents = "first\nsecond\nthird\nfourth\n";
    let edited = "first\nsecond\nthird\nedited\n";
    fs::write(&old, contents)?;
    copy.commit(vec![copy.change("original.txt")?])?;
    copy.run(Operation::Delete, vec![copy.file("original.txt", false)?])?;
    fs::write(&new, edited)?;
    copy.run(
        Operation::Stage { renames: vec![] },
        vec![copy.change("renamed.txt")?],
    )?;
    copy.run(
        Operation::SetProperty {
            name: "custom".into(),
            expected: None,
            value: Some(b"keep".to_vec()),
        },
        vec![copy.file("renamed.txt", false)?],
    )?;
    let selection = copy.status(false)?.entries;
    let Reply::Candidates(renames) = copy.run(
        Operation::RenameCandidates { staging: false },
        selection.clone(),
    )?
    else {
        bail!("Missing candidates")
    };
    let [pair] = renames.as_slice() else {
        bail!("Expected one candidate")
    };
    assert_eq!(pair.similarity, 75);
    assert_eq!(pair.source, old);
    assert_eq!(pair.destination, new);
    let timestamp = fs::metadata(&new)?.modified()?;
    fs::write(&new, "first\nsecond\nthird\nmodify\n")?;
    fs::File::options()
        .write(true)
        .open(&new)?
        .set_modified(timestamp)?;
    assert!(
        copy.run(
            Operation::Stage {
                renames: renames.clone()
            },
            selection.clone()
        )
        .is_err()
    );
    assert_eq!(copy.change("original.txt")?.state, State::Deleted);
    assert_eq!(copy.change("renamed.txt")?.state, State::Added);
    fs::write(&new, edited)?;
    fs::File::options()
        .write(true)
        .open(&new)?
        .set_modified(timestamp)?;
    copy.run(
        Operation::Commit(CommitOptions {
            renames,
            message: "Commit scheduled rename".into(),
            ..Default::default()
        }),
        selection,
    )?;
    let second = project.checkout("verify", "")?;
    assert_eq!(fs::read_to_string(second.root.join("renamed.txt"))?, edited);
    assert!(!second.root.join("original.txt").exists());
    let Reply::Inspect { properties, .. } = second.run(
        Operation::Inspect {
            path: second.root.join("renamed.txt"),
            remote: false,
        },
        vec![],
    )?
    else {
        bail!("Missing properties")
    };
    assert_eq!(
        properties.get("custom").map(Vec::as_slice),
        Some(b"keep".as_slice())
    );
    let Reply::Log { entries: log, .. } = second.run(
        Operation::Log {
            path: None,
            start: Revision::Head,
            limit: 2,
        },
        vec![],
    )?
    else {
        bail!("Missing log")
    };
    assert!(
        log.first()
            .is_some_and(|entry| entry.paths.iter().any(|item| {
                item.copy_from
                    .as_ref()
                    .is_some_and(|(path, _)| path.ends_with("original.txt"))
            }))
    );
    Ok(())
}

#[test]
fn schedule_move_ignore_and_changelist() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("scheduling", "")?;
    let file = "source.txt";
    let moved = "new.txt";
    let content = "history";
    fs::write(copy.root.join(file), content)?;
    copy.run(
        Operation::Stage { renames: vec![] },
        vec![copy.change(file)?],
    )?;
    assert_eq!(copy.change(file)?.state, State::Added);
    copy.run(Operation::Unstage, vec![copy.change(file)?])?;
    assert_eq!(copy.change(file)?.state, State::Unversioned);
    copy.commit(vec![copy.change(file)?])?;
    fs::rename(copy.root.join(file), copy.root.join(moved))?;
    let selection = copy.status(false)?.entries;
    let Reply::Candidates(renames) = copy.run(
        Operation::RenameCandidates { staging: true },
        selection.clone(),
    )?
    else {
        bail!("No candidates")
    };
    assert_eq!(renames.len(), 1);
    copy.run(Operation::Stage { renames }, selection)?;
    let destination = copy.change(moved)?;
    assert_eq!(destination.moved_from, Some(copy.root.join(file)));
    assert!(copy.commit(vec![destination]).is_err());
    let diff = copy.diff(Comparison::Working(copy.root.join(moved)))?;
    assert_eq!(diff.before, diff.after);
    copy.commit(copy.status(false)?.entries)?;
    copy.run(
        Operation::Changelist {
            name: Some("review".into()),
        },
        vec![copy.file(moved, false)?],
    )?;
    assert_eq!(copy.file(moved, false)?.changelist, "review");
    fs::write(copy.root.join("ignore.tmp"), "test")?;
    let ignore = |preview| Operation::Ignore {
        directory: copy.root.clone(),
        pattern: "*.tmp".into(),
        recursive: false,
        preview,
    };
    let Reply::Preview(matches) = copy.run(ignore(true), vec![])? else {
        bail!("No preview")
    };
    assert_eq!(matches.paths, vec![copy.root.join("ignore.tmp")]);
    copy.run(ignore(false), vec![])?;
    assert!(copy.change("ignore.tmp").is_err());
    let Reply::Status(all) = copy.run(
        Operation::Status(StatusOptions {
            directory: Some(copy.root.clone()),
            ignored: true,
            ..Default::default()
        }),
        vec![],
    )?
    else {
        bail!("No files")
    };
    assert!(
        all.entries
            .iter()
            .any(|entry| entry.state == State::Ignored)
    );
    Ok(())
}

#[test]
fn branch_merge_preview_and_commit_tracking() -> Result<()> {
    let project = Project::new()?;
    let root = project.checkout("whole", "")?;
    fs::create_dir(root.root.join("trunk"))?;
    fs::create_dir(root.root.join("branches"))?;
    fs::write(root.root.join("trunk/a.txt"), "one\n")?;
    fs::write(root.root.join("trunk/recreated.txt"), "saved")?;
    fs::create_dir_all(root.root.join("trunk/old/nested"))?;
    fs::write(root.root.join("trunk/old/nested/file.txt"), "removed")?;
    root.commit(root.status(false)?.entries)?;
    let source = format!("{}/trunk", project.url);
    let destination = format!("{}/branches/work", project.url);
    root.run(
        Operation::Branch {
            source,
            destination: destination.clone(),
            revision: Revision::Head,
            message: "branch".into(),
        },
        vec![],
    )?;
    let trunk = project.checkout("trunk", "/trunk")?;
    let branch = project.checkout("work", "/branches/work")?;
    fs::write(branch.root.join("a.txt"), "two\n")?;
    branch.run(Operation::Delete, vec![branch.file("old", false)?])?;
    branch.commit(branch.status(false)?.entries)?;
    trunk.update(Revision::Head)?;
    let preview = Operation::PreviewMerge {
        source: destination,
    };
    let Reply::Merge(plan) = trunk.run(preview.clone(), vec![])? else {
        bail!("No merge preview")
    };
    assert!(plan.conflicts.is_empty());
    assert_eq!(plan.destination, format!("{}/trunk", project.url));
    assert_eq!(
        plan.destination_revision,
        trunk.status(false)?.info.revision
    );
    assert_eq!(
        plan.changes.get(&trunk.root.join("a.txt")),
        Some(&State::Modified)
    );
    assert_eq!(fs::read_to_string(trunk.root.join("a.txt"))?, "one\n");
    fs::write(trunk.root.join("a.txt"), "local\n")?;
    let error = trunk
        .run(Operation::Merge(plan), vec![])
        .expect_err("dirty merge target");
    assert!(error.to_string().contains("preview the merge again"));
    fs::write(trunk.root.join("a.txt"), "one\n")?;
    let Reply::Merge(plan) = trunk.run(preview, vec![])? else {
        bail!("No second preview")
    };
    let Reply::Merged {
        message: report,
        paths,
    } = trunk.run(Operation::Merge(plan), vec![])?
    else {
        bail!("Missing merge result");
    };
    assert!(
        report.contains("5 changed · 0 conflicts · 0 skipped"),
        "{report}"
    );
    assert_eq!(
        paths,
        std::collections::BTreeSet::from([
            trunk.root.clone(),
            trunk.root.join("a.txt"),
            trunk.root.join("old"),
            trunk.root.join("old/nested"),
            trunk.root.join("old/nested/file.txt"),
        ])
    );
    assert_eq!(fs::read_to_string(trunk.root.join("a.txt"))?, "two\n");
    assert!(trunk.commit(vec![trunk.change("a.txt")?]).is_err());
    let reviewed = trunk.status(false)?.entries;
    assert!(reviewed.iter().all(|entry| paths.contains(&entry.path)));
    let file = "recreated.txt";
    trunk.run(Operation::Delete, vec![trunk.file(file, false)?])?;
    fs::write(trunk.root.join(file), "edits")?;
    assert!(trunk.commit(reviewed.clone()).is_err());
    fs::write(trunk.root.join(file), "saved")?;
    assert!(trunk.change(file)?.identical_recreation());
    trunk.commit(reviewed)?;
    assert!(trunk.change(file)?.identical_recreation());
    trunk.run(Operation::Unstage, vec![trunk.change(file)?])?;
    assert!(trunk.status(false)?.entries.is_empty());
    let verified = project.checkout("merged", "/trunk")?;
    assert!(!verified.root.join("old").exists());
    assert_eq!(fs::read_to_string(verified.root.join(file))?, "saved");
    let invalid = Operation::PreviewMerge {
        source: "https://invalid.invalid/project".into(),
    };
    let error = trunk
        .run(invalid, vec![])
        .expect_err("cross-repository source");
    assert!(error.to_string().contains("current repository"));
    Ok(())
}

#[test]
fn numbered_update_checks_case_insensitive_collisions_before_stashing() -> Result<()> {
    let project = Project::new()?;
    let writer = project.checkout("writer", "")?;
    fs::create_dir(writer.root.join("Assets"))?;
    fs::write(writer.root.join("Assets/logo.txt"), "versioned")?;
    fs::write(writer.root.join("other.txt"), "versioned")?;
    writer.commit(writer.status(false)?.entries)?;
    writer.update(Revision::Head)?;
    writer.run(Operation::Delete, vec![writer.file("Assets", false)?])?;
    writer.commit(writer.status(false)?.entries)?;
    let copy = project.checkout("reader", "")?;
    fs::create_dir(copy.root.join("assets"))?;
    fs::write(copy.root.join("assets/logo.txt"), "local")?;
    fs::write(copy.root.join("other.txt"), "pending change")?;
    let Err(error) = copy.update(Revision::Number(1)) else {
        bail!("Update overwrote an unversioned folder")
    };
    ensure!(
        error.to_string().contains("Unversioned obstruction"),
        "{error:#}"
    );
    assert_eq!(
        fs::read_to_string(copy.root.join("assets/logo.txt"))?,
        "local"
    );
    assert_eq!(
        fs::read_to_string(copy.root.join("other.txt"))?,
        "pending change"
    );
    assert!(copy.stashes()?.is_empty());
    assert_eq!(copy.file("other.txt", false)?.revision, 2);
    Ok(())
}

#[test]
fn numbered_update_rejects_a_file_replacing_a_folder_with_local_children() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("wc", "")?;
    let assets = copy.root.join("Assets");
    let other = copy.root.join("other.txt");
    fs::write(&assets, "file")?;
    fs::write(&other, "initial")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    copy.run(Operation::Delete, vec![copy.file("Assets", false)?])?;
    copy.commit(copy.status(false)?.entries)?;
    fs::create_dir(&assets)?;
    fs::write(assets.join("tracked.txt"), "tracked")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    copy.run(
        Operation::Ignore {
            directory: assets.clone(),
            pattern: "*.tmp".into(),
            recursive: false,
            preview: false,
        },
        vec![],
    )?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    fs::write(&other, "unshelved")?;
    for child in ["local.txt", "ignored.tmp"] {
        let local = assets.join(child);
        fs::write(&local, "untouched")?;
        if child == "ignored.tmp" {
            assert!(copy.change("Assets/ignored.tmp").is_err());
        }
        let error = copy
            .update(Revision::Number(1))
            .expect_err("a local child obstructs the file");
        assert!(
            error.to_string().contains("Unversioned obstruction"),
            "{error:#}"
        );
        assert_eq!(fs::read_to_string(&local)?, "untouched");
        assert_eq!(fs::read_to_string(&other)?, "unshelved");
        assert!(copy.stashes()?.is_empty());
        fs::remove_file(local)?;
    }
    Ok(())
}

#[test]
fn resolve_sides_reject_property_tree_and_combined_conflicts() -> Result<()> {
    let project = Project::new()?;
    let mine = project.checkout("mine", "")?;
    for name in ["property", "combined", "tree"] {
        fs::write(mine.root.join(name), "base\n")?;
    }
    fs::create_dir(mine.root.join("folder"))?;
    fs::write(mine.root.join("folder/file"), "base")?;
    mine.commit(mine.status(false)?.entries)?;
    let theirs = project.checkout("theirs", "")?;
    for (copy, value) in [(&mine, "mine"), (&theirs, "theirs")] {
        for name in ["property", "combined", "folder"] {
            copy.run(
                Operation::SetProperty {
                    name: "custom".into(),
                    expected: None,
                    value: Some(value.as_bytes().to_vec()),
                },
                vec![copy.file(name, false)?],
            )?;
        }
        fs::write(copy.root.join("combined"), format!("{value}\n"))?;
    }
    fs::write(mine.root.join("tree"), "local edit\n")?;
    theirs.run(Operation::Delete, vec![theirs.file("tree", false)?])?;
    theirs.commit(theirs.status(false)?.entries)?;
    mine.update(Revision::Head)?;
    fs::write(mine.root.join("folder/file"), "local")?;
    let child = mine.change("folder/file")?;
    assert!(
        mine.run(Operation::Stash(StashAction::Preview), vec![child.clone()])
            .is_err()
    );
    assert!(mine.stash(vec![child]).is_err());
    assert_eq!(fs::read_to_string(mine.root.join("folder/file"))?, "local");
    for (name, kind) in [
        ("property", ConflictKind::Property),
        ("combined", ConflictKind::Multiple),
        ("tree", ConflictKind::Tree),
    ] {
        let entry = mine.change(name)?;
        assert_eq!(entry.conflict, Some(kind), "{name}");
        let before = fs::read(&entry.path)?;
        for choice in [Resolution::Mine, Resolution::Theirs] {
            assert!(
                mine.run(Operation::Resolve(choice), vec![entry.clone()])
                    .is_err()
            );
            assert_eq!(fs::read(&entry.path)?, before);
        }
    }
    Ok(())
}

#[test]
fn conflict_resolution_and_update_to_revision() -> Result<()> {
    let project = Project::new()?;
    let a = project.checkout("a", "")?;
    let file = "file.txt";
    let path = a.root.join(file);
    fs::write(&path, "base\n")?;
    a.commit(vec![a.change(file)?])?;
    let b = project.checkout("b", "")?;
    fs::write(b.root.join(file), "theirs\n")?;
    b.commit(vec![b.change(file)?])?;
    fs::write(&path, "mine\n")?;
    a.update(Revision::Head)?;
    let conflict = a.change(file)?;
    assert_eq!(conflict.conflict, Some(ConflictKind::Text));
    assert!(a.commit(vec![conflict.clone()]).is_err());
    let preview = Operation::PreviewUpdate { revision: 1 };
    assert!(!preview.mutates());
    assert!(a.run(preview.clone(), vec![]).is_err());
    a.run(Operation::Resolve(Resolution::Mine), vec![conflict])?;
    assert_eq!(fs::read_to_string(&path)?, "mine\n");
    assert!(a.change(file)?.conflict.is_none());
    fs::write(a.root.join("notes.txt"), "unversioned")?;
    let previous = a.stashes()?.len();
    let Reply::UpdatePreview {
        revision: 1,
        changes: 1,
        fingerprint,
    } = a.run(preview, vec![])?
    else {
        bail!("Expected one local change");
    };
    assert_eq!(a.stashes()?.len(), previous);
    assert_eq!(fs::read_to_string(&path)?, "mine\n");
    fs::write(&path, "late\n")?;
    assert!(
        a.run(
            Operation::Update {
                revision: Revision::Number(1),
                include_externals: false,
                approved: Some(fingerprint)
            },
            vec![]
        )
        .is_err()
    );
    assert_eq!(fs::read_to_string(&path)?, "late\n");
    assert_eq!(a.stashes()?.len(), previous);
    a.update(Revision::Number(1))?;
    assert_eq!(fs::read_to_string(&path)?, "base\n");
    assert_eq!(fs::read_to_string(a.root.join("notes.txt"))?, "unversioned");
    assert_eq!(a.file(file, false)?.revision, 1);
    assert!(!a.stashes()?.is_empty());
    Ok(())
}

#[test]
fn import_hare_stash_with_binary_and_root_properties_and_skip_corrupt_neighbors() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("copy", "")?;
    let file = copy.root.join("data.bin");
    let source = project.directory.path().join("hare");
    fs::write(&file, [0, 255, 1])?;
    copy.commit(vec![copy.change("data.bin")?])?;
    fs::create_dir_all(source.join("base"))?;
    fs::create_dir_all(source.join("working"))?;
    fs::write(source.join("base/data.bin"), [0, 255, 1])?;
    fs::write(source.join("working/data.bin"), [0, 254, 42])?;
    let mut data = serde_json::json!({
        "Id":"saved","Message":"移行テスト","CreatedAt":"2026-01-10T01:00:00+09:00",
        "WorkingCopyRoot":copy.root,"Revision":1,
        "Items":[
            {"RelativePath":".","IsDirectory":true,"Kind":"Modified","ContentChanged":false,"HasBaseContent":false,
             "HasWorkingContent":false,"BaseProperties":{},"WorkingProperties":{"custom":"b2s="}},
            {"RelativePath":"data.bin","IsDirectory":false,"Kind":"Modified","ContentChanged":true,"HasBaseContent":true,
             "HasWorkingContent":true,"BaseProperties":{"svn:mime-type":"YXBwbGljYXRpb24vb2N0ZXQtc3RyZWFt"},
             "WorkingProperties":{"svn:mime-type":"YXBwbGljYXRpb24vb2N0ZXQtc3RyZWFt"}}
        ]
    });
    let import = Operation::Stash(StashAction::Import {
        source: source.clone(),
    });
    let mut damaged = data.clone();
    *damaged
        .pointer_mut("/Items/1/HasWorkingContent")
        .context("Invalid fixture")? = false.into();
    fs::write(
        source.join("stash.json"),
        serde_json::to_vec_pretty(&damaged)?,
    )?;
    assert!(copy.run(import.clone(), vec![]).is_err());
    *damaged
        .pointer_mut("/Items/1/HasBaseContent")
        .context("Invalid fixture")? = false.into();
    fs::write(
        source.join("stash.json"),
        serde_json::to_vec_pretty(&damaged)?,
    )?;
    assert!(copy.run(import.clone(), vec![]).is_err());
    fs::write(source.join("stash.json"), serde_json::to_vec_pretty(&data)?)?;
    let other = project.checkout("other", "")?;
    assert!(other.run(import.clone(), vec![]).is_err());
    copy.run(import.clone(), vec![])?;
    let stash = copy.stashes()?.pop().context("Missing import")?;
    assert_eq!(stash.items.len(), 2);
    assert_eq!(stash.message, "移行テスト");
    assert_eq!(fs::read(&file)?, [0, 255, 1]);
    copy.run(
        Operation::Stash(StashAction::Apply {
            id: stash.id.clone(),
            paths: vec![],
            copy_sources: Default::default(),
            remove_after: false,
        }),
        vec![],
    )?;
    assert_eq!(fs::read(file)?, [0, 254, 42]);
    let Reply::Inspect { properties, .. } = copy.run(
        Operation::Inspect {
            path: copy.root.clone(),
            remote: false,
        },
        vec![],
    )?
    else {
        bail!("Missing root")
    };
    assert_eq!(
        properties.get("custom").map(Vec::as_slice),
        Some(b"ok".as_slice())
    );
    let path = data
        .pointer_mut("/Items/1/RelativePath")
        .context("Fixture path")?;
    *path = serde_json::json!("../outside.bin");
    fs::write(source.join("stash.json"), serde_json::to_vec_pretty(&data)?)?;
    assert!(copy.run(import, vec![]).is_err());
    let storage = project.directory.path().join("storage/stashes");
    let damaged = fs::read_dir(storage)?
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .find(|entry| entry.path().join(&stash.id).is_dir())
        .context("Storage")?
        .path()
        .join("damaged");
    fs::create_dir(&damaged)?;
    fs::write(damaged.join("manifest"), "corrupt")?;
    let Reply::Stashes { stashes, warnings } =
        copy.run(Operation::Stash(StashAction::List), vec![])?
    else {
        bail!("No list")
    };
    assert_eq!(stashes.len(), 1);
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings
            .first()
            .is_some_and(|warning| warning.contains("damaged"))
    );
    Ok(())
}

#[test]
fn hidden_edits_with_unchanged_timestamps_survive_destructive_operations() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("base", "")?;
    fs::create_dir(copy.root.join("dir"))?;
    fs::write(copy.root.join("dir/a"), "old")?;
    copy.commit(copy.status(false)?.entries)?;
    fs::write(copy.root.join("dir/a"), "newer")?;
    copy.commit(copy.status(false)?.entries)?;
    let copy = project.checkout("checkout", "")?;
    let file = copy.root.join("dir/a");
    let timestamp = fs::metadata(&file)?.modified()?;
    fs::write(&file, "local")?;
    fs::File::options()
        .write(true)
        .open(&file)?
        .set_modified(timestamp)?;
    let entry = copy.file("dir/a", false)?;
    assert_eq!(entry.state, State::Normal);
    let Reply::Restore(plan) = copy.run(
        Operation::PreviewRestore {
            path: copy.root.join("dir"),
            revision: 1,
        },
        vec![],
    )?
    else {
        bail!("No restore preview")
    };
    assert!(copy.run(Operation::Restore(plan), vec![]).is_err());
    assert!(copy.run(Operation::Delete, vec![entry]).is_err());
    assert!(
        copy.run(Operation::Delete, vec![copy.file("dir", false)?])
            .is_err()
    );
    assert!(copy.update(Revision::Number(1)).is_err());
    assert_eq!(fs::read_to_string(&file)?, "local");
    Ok(())
}

#[test]
fn rename_allows_case_changes_but_preserves_scheduled_destinations() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("wc", "")?;
    fs::write(copy.root.join("name.txt"), "tracked")?;
    fs::write(copy.root.join("gone.txt"), "gone")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.run(Operation::Delete, vec![copy.file("gone.txt", false)?])?;
    fs::write(copy.root.join("extra.txt"), "local")?;
    let rename = |from: &str, to: &str| -> Result<()> {
        copy.run(
            Operation::Rename { name: to.into() },
            vec![copy.file(from, false)?],
        )?;
        Ok(())
    };
    assert!(rename("extra.txt", "gone.txt").is_err());
    assert!(!copy.root.join("gone.txt").exists());
    rename("extra.txt", "Extra.txt")?;
    rename("name.txt", "Name.txt")?;
    let names = fs::read_dir(&copy.root)?
        .map(|item| item.map(|entry| entry.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    for name in ["Extra.txt", "Name.txt"] {
        assert!(
            names.iter().any(|file| file == name),
            "Missing {name} in {names:?}"
        );
    }
    assert_eq!(fs::read_to_string(copy.root.join("Name.txt"))?, "tracked");
    let moved = copy
        .status(false)?
        .entries
        .into_iter()
        .filter(|entry| entry.partner().is_some())
        .collect::<Vec<_>>();
    ensure!(
        moved.len() == 2,
        "Expected a case-only SVN move. Got {:?}",
        copy.status(false)?.entries
    );
    let id = copy.stash(moved)?;
    assert!(copy.file("name.txt", false)?.state == State::Normal);
    copy.run(
        Operation::Stash(StashAction::Apply {
            id,
            paths: Vec::new(),
            copy_sources: Default::default(),
            remove_after: false,
        }),
        vec![],
    )?;
    copy.commit(vec![copy.change("Name.txt")?, copy.change("name.txt")?])?;
    let verified = project.checkout("renamed", "")?;
    assert_eq!(
        fs::read_to_string(verified.root.join("Name.txt"))?,
        "tracked"
    );
    assert!(
        fs::read_dir(verified.root)?
            .any(|file| file.is_ok_and(|entry| entry.file_name() == "Name.txt"))
    );
    Ok(())
}

#[test]
fn restore_rejects_reused_paths_in_both_directions_and_inside_folders() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("wc", "")?;
    let folder = copy.root.join("folder");
    let name = "folder/reused.txt";
    let path = copy.root.join(name);
    fs::create_dir(&folder)?;
    fs::write(&path, "historical")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    let old = project.checkout("old", "")?;
    copy.run(Operation::Delete, vec![copy.file(name, false)?])?;
    copy.commit(copy.status(false)?.entries)?;
    fs::write(&path, "new item")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    for (wc, revision, contents) in [(&copy, 1, "new item"), (&old, 3, "historical")] {
        for target in [name, "folder"] {
            let error = wc
                .run(
                    Operation::PreviewRestore {
                        path: wc.root.join(target),
                        revision,
                    },
                    vec![],
                )
                .expect_err("a reused URL must not be treated as the same file");
            assert!(error.to_string().contains("history"), "{error:#}");
            assert_eq!(fs::read_to_string(wc.root.join(name))?, contents);
            assert!(wc.status(false)?.entries.is_empty());
        }
    }
    Ok(())
}

#[test]
fn deleted_item_restore_checks_the_parent_history_again_after_preview() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("wc", "")?;
    let folder = copy.root.join("folder");
    let file = folder.join("old.txt");
    fs::create_dir(&folder)?;
    fs::write(&file, "old")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.run(Operation::Delete, vec![copy.file("folder/old.txt", false)?])?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    let preview = Operation::PreviewRestore {
        path: file.clone(),
        revision: 1,
    };
    let Reply::Restore(plan) = copy.run(preview.clone(), vec![])? else {
        bail!("Missing preview")
    };
    copy.run(Operation::Delete, vec![copy.file("folder", false)?])?;
    copy.commit(copy.status(false)?.entries)?;
    fs::create_dir(&folder)?;
    fs::write(folder.join("new.txt"), "unrelated folder")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    for operation in [preview, Operation::Restore(plan)] {
        let error = copy
            .run(operation, vec![])
            .expect_err("the parent folder was recreated");
        assert!(error.to_string().contains("history"), "{error:#}");
        assert!(!file.try_exists()?);
        assert_eq!(
            fs::read_to_string(folder.join("new.txt"))?,
            "unrelated folder"
        );
    }
    Ok(())
}

#[test]
fn restore_uses_history_for_deleted_files_and_missing_subtrees() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("wc", "")?;
    let folder = copy.root.join("folder @");
    let file = "folder @/文書.txt";
    let nested = "folder @/sub/nested.txt";
    fs::create_dir_all(folder.join("sub"))?;
    fs::write(copy.root.join(file), "original")?;
    fs::write(copy.root.join(nested), "nested")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    copy.run(Operation::Delete, vec![copy.file(file, false)?])?;
    copy.run(Operation::Delete, vec![copy.file("folder @/sub", false)?])?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    let single = project.checkout("restore-single", "")?;
    let Reply::Restore(single_plan) = single.run(
        Operation::PreviewRestore {
            path: single.root.join(file),
            revision: 1,
        },
        vec![],
    )?
    else {
        bail!("Missing deleted file restore preview");
    };
    assert_eq!(single_plan.additions, vec![single.root.join(file)]);
    single.run(Operation::Restore(single_plan), vec![])?;
    assert!(single.file(file, false)?.copied);
    assert_eq!(fs::read_to_string(single.root.join(file))?, "original");
    let Reply::Restore(plan) = copy.run(
        Operation::PreviewRestore {
            path: folder,
            revision: 1,
        },
        vec![],
    )?
    else {
        bail!("Missing folder restore preview");
    };
    assert_eq!(plan.additions.len(), 3);
    copy.run(Operation::Restore(plan), vec![])?;
    assert_eq!(fs::read_to_string(copy.root.join(file))?, "original");
    assert_eq!(fs::read_to_string(copy.root.join(nested))?, "nested");
    for name in [file, "folder @/sub", nested] {
        assert!(copy.file(name, false)?.copied, "{name}");
    }
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    let Reply::Log { entries, .. } = copy.run(
        Operation::Log {
            path: None,
            start: Revision::Head,
            limit: 1,
        },
        vec![],
    )?
    else {
        bail!("Missing log after commit")
    };
    let committed = entries.first().context("Missing restored revision")?;
    assert_eq!(committed.revision, 3);
    for name in [file, "folder @/sub"] {
        let item = committed
            .paths
            .iter()
            .find(|entry| entry.path.ends_with(name))
            .context("Missing restored item")?;
        assert_eq!(item.copy_from, Some((format!("/{name}"), 1)));
    }
    Ok(())
}

#[test]
fn stash_restored_copies_with_history_and_local_edits() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("wc", "")?;
    let group = "parent/sub @";
    let root = copy.root.join("parent");
    let folder = copy.root.join(group);
    let nested = "parent/sub @/child.txt";
    let child = copy.root.join(nested);
    let single = "parent/日本語.bin";
    let file = copy.root.join(single);
    fs::create_dir_all(&folder)?;
    fs::write(&file, [0, 1, 2])?;
    fs::write(&child, "first\nsecond\n")?;
    fs::write(folder.join("unchanged.txt"), "original")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    for name in [single, group] {
        copy.run(Operation::Delete, vec![copy.file(name, false)?])?;
    }
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    let Reply::Restore(plan) = copy.run(
        Operation::PreviewRestore {
            path: root,
            revision: 1,
        },
        vec![],
    )?
    else {
        bail!("Missing restore preview")
    };
    copy.run(Operation::Restore(plan), vec![])?;
    let mut stale = copy.change(group)?;
    let (url, _) = stale
        .copy_from
        .as_mut()
        .context("Missing origin in copy status")?;
    assert!(
        url.ends_with("/parent/sub%20@") || url.ends_with("/parent/sub%20%40"),
        "{url}"
    );
    url.push_str("-other");
    assert!(copy.stash(vec![stale]).is_err());
    assert!(copy.stashes()?.is_empty());
    assert_eq!(fs::read_to_string(&child)?, "first\nsecond\n");
    fs::write(&child, "first\nchanged\n")?;
    fs::write(&file, [0, 8, 2])?;
    copy.run(
        Operation::SetProperty {
            name: "custom".into(),
            expected: None,
            value: Some(b"value".to_vec()),
        },
        vec![copy.file(nested, false)?],
    )?;
    assert!(copy.stash(vec![copy.change(group)?]).is_err());
    assert_eq!(fs::read_to_string(&child)?, "first\nchanged\n");
    let id = copy.stash(copy.status(false)?.entries)?;
    let stash = copy
        .stashes()?
        .into_iter()
        .find(|item| item.id == id)
        .context("Missing copied stash")?;
    assert_eq!(stash.items.len(), 4);
    assert_eq!(stash.copy_sources.len(), 2);
    assert!(copy.status(false)?.entries.is_empty());
    assert!(!folder.try_exists()? && !file.try_exists()?);
    let apply = |paths, copy_sources, remove_after| {
        Operation::Stash(StashAction::Apply {
            id: id.clone(),
            paths,
            copy_sources,
            remove_after,
        })
    };
    let unreviewed = apply(vec![], Default::default(), true);
    assert!(!unreviewed.uses_network());
    assert!(copy.run(unreviewed, vec![]).is_err());
    assert!(!folder.try_exists()? && !file.try_exists()?);
    let mut sources = stash.copy_sources.clone();
    sources.remove(&PathBuf::from(single));
    let single_child = apply(vec![PathBuf::from(nested)], sources.clone(), false);
    assert!(copy.run(single_child, vec![]).is_err());
    let selected = stash.selection_for(std::path::Path::new(nested), false);
    assert_eq!(selected.len(), 3);
    let partial = apply(selected.into_iter().collect(), sources, true);
    assert!(partial.uses_network());
    fs::create_dir(&folder)?;
    fs::write(&child, "unrelated")?;
    assert!(copy.run(partial.clone(), vec![]).is_err());
    assert_eq!(fs::read_to_string(&child)?, "unrelated");
    fs::remove_file(&child)?;
    fs::remove_dir(&folder)?;
    copy.run(partial, vec![])?;
    assert_eq!(fs::read_to_string(&child)?, "first\nchanged\n");
    assert!(copy.change(nested)?.properties.changed());
    assert!(!file.try_exists()?);
    assert_eq!(copy.stashes()?.len(), 1);
    copy.run(apply(vec![], stash.copy_sources, true), vec![])?;
    assert_eq!(fs::read(&file)?, [0, 8, 2]);
    assert_eq!(
        fs::read_to_string(folder.join("unchanged.txt"))?,
        "original"
    );
    assert!(copy.stashes()?.is_empty());
    for name in [single, group, nested] {
        assert!(copy.file(name, false)?.copied, "{name}");
    }
    copy.commit(copy.status(false)?.entries)?;
    let other = project.checkout("verified", "")?;
    assert_eq!(
        fs::read_to_string(other.root.join(nested))?,
        "first\nchanged\n"
    );
    assert_eq!(fs::read(other.root.join(single))?, [0, 8, 2]);
    Ok(())
}

#[test]
fn restore_stops_before_writing_when_another_file_cannot_be_deleted() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("copy", "")?;
    let folder = copy.root.join("folder");
    let first = folder.join("a.txt");
    let other = folder.join("b.txt");
    fs::create_dir(&folder)?;
    fs::write(&first, "older")?;
    copy.commit(copy.status(false)?.entries)?;
    fs::write(&first, "newer")?;
    fs::write(&other, "b")?;
    copy.commit(copy.status(false)?.entries)?;
    fs::write(&other, "keep local")?;
    let Reply::Restore(plan) = copy.run(
        Operation::PreviewRestore {
            path: folder,
            revision: 1,
        },
        vec![],
    )?
    else {
        bail!("Missing restore preview")
    };
    assert!(plan.removals.contains(&other));
    assert!(copy.run(Operation::Restore(plan), vec![]).is_err());
    assert_eq!(fs::read_to_string(first)?, "newer");
    assert_eq!(fs::read_to_string(other)?, "keep local");
    Ok(())
}

#[test]
fn partial_folder_deletions_and_backup_retention() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("partial", "")?;
    fs::create_dir(copy.root.join("old"))?;
    fs::write(copy.root.join("old/a"), "a")?;
    fs::write(copy.root.join("old/b"), "b")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    copy.run(Operation::Delete, vec![copy.file("old", false)?])?;
    let id = copy.stash(copy.status(false)?.entries)?;
    let apply = |id: String, paths: Vec<PathBuf>| {
        copy.run(
            Operation::Stash(StashAction::Apply {
                id,
                paths,
                copy_sources: Default::default(),
                remove_after: true,
            }),
            vec![],
        )
    };
    assert!(apply(id.clone(), vec!["old".into(), "old/a".into()]).is_err());
    assert!(copy.status(false)?.entries.is_empty());
    apply(id, vec!["old/a".into()])?;
    assert_eq!(copy.change("old/a")?.state, State::Deleted);
    assert_eq!(fs::read_to_string(copy.root.join("old/b"))?, "b");
    assert_eq!(copy.stashes()?.len(), 1);
    copy.run(
        Operation::Revert { unlock: false },
        copy.status(false)?.entries,
    )?;
    let backup = copy
        .stashes()?
        .into_iter()
        .find(|stash| !stash.manual)
        .context("Missing automatic backup")?;
    apply(backup.id, Vec::new())?;
    assert_eq!(copy.stashes()?.len(), 2);
    assert_eq!(copy.change("old/a")?.state, State::Deleted);
    Ok(())
}

#[test]
fn partial_stash_application_includes_required_added_parent_and_retains_stash() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("wc", "")?;
    fs::create_dir_all(copy.root.join("folder/sub"))?;
    let child = PathBuf::from("folder/sub/file.txt");
    let file = copy.root.join(&child);
    fs::write(&file, "text")?;
    copy.run(
        Operation::Stage {
            renames: Vec::new(),
        },
        copy.status(false)?.entries,
    )?;
    let id = copy.stash(copy.status(false)?.entries)?;
    assert!(!file.exists());
    copy.run(
        Operation::Stash(StashAction::Apply {
            id,
            paths: vec![child],
            copy_sources: Default::default(),
            remove_after: true,
        }),
        vec![],
    )?;
    assert_eq!(copy.change("folder/sub")?.state, State::Added);
    assert_eq!(fs::read_to_string(&file)?, "text");
    assert_eq!(copy.stashes()?.len(), 1);
    Ok(())
}

#[test]
fn unstage_deleted_tree_and_commit_missing_tree() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("wc", "")?;
    fs::create_dir_all(copy.root.join("folder/sub"))?;
    let file = copy.root.join("folder/sub/file.txt");
    fs::write(&file, "text")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    copy.run(Operation::Delete, vec![copy.file("folder", false)?])?;
    assert!(!file.exists());
    assert!(
        copy.run(Operation::Unstage, vec![copy.change("folder")?])
            .is_err()
    );
    copy.run(Operation::Unstage, copy.status(false)?.entries)?;
    assert!(!file.exists());
    assert_eq!(copy.change("folder")?.state, State::Missing);
    copy.commit(copy.status(false)?.entries)?;
    assert!(copy.status(false)?.entries.is_empty());
    let second = project.checkout("second", "")?;
    assert!(!second.root.join("folder").exists());
    Ok(())
}

#[test]
fn two_moves_from_a_deleted_parent_keep_their_history() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("deleted", "")?;
    fs::create_dir_all(copy.root.join("old/nested"))?;
    for name in ["first", "second", "deleted"] {
        fs::write(copy.root.join("old/nested").join(name), name)?;
    }
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    copy.run(Operation::Delete, vec![copy.file("old", false)?])?;
    for name in ["first", "second"] {
        fs::write(copy.root.join(name), name)?;
    }
    let selection = copy.status(false)?.entries;
    let Reply::Candidates(renames) = copy.run(
        Operation::RenameCandidates { staging: true },
        selection.clone(),
    )?
    else {
        bail!("No suggestions for deleted parent")
    };
    assert_eq!(renames.len(), 2);
    copy.run(Operation::Stage { renames }, selection)?;
    assert!(!copy.root.join("old").exists());
    assert_eq!(copy.change("old")?.state, State::Deleted);
    for name in ["first", "second"] {
        assert!(copy.change(name)?.copied);
    }
    copy.commit(copy.status(false)?.entries)?;
    let verify = project.checkout("checked", "")?;
    assert!(!verify.root.join("old").exists());
    for name in ["first", "second"] {
        assert_eq!(fs::read_to_string(verify.root.join(name))?, name);
    }
    Ok(())
}

#[test]
fn detect_move_from_missing_parent_before_scheduling_directory_deletion() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("wc", "")?;
    fs::create_dir(copy.root.join("old"))?;
    fs::write(copy.root.join("old/file.txt"), "text")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    fs::rename(copy.root.join("old"), copy.root.join("new"))?;
    let selection = copy.status(false)?.entries;
    let Reply::Candidates(renames) = copy.run(
        Operation::RenameCandidates { staging: true },
        selection.clone(),
    )?
    else {
        bail!("No move suggestions")
    };
    assert_eq!(renames.len(), 1, "{selection:#?}");
    copy.run(Operation::Stage { renames }, selection)?;
    assert!(copy.change("new/file.txt")?.copied);
    let id = copy.stash(copy.status(false)?.entries)?;
    ensure!(
        copy.status(false)?.entries.is_empty(),
        "Stash left {:?}",
        copy.status(false)?.entries
    );
    copy.run(
        Operation::Stash(StashAction::Apply {
            id,
            paths: Vec::new(),
            copy_sources: Default::default(),
            remove_after: false,
        }),
        vec![],
    )?;
    assert!(copy.change("new/file.txt")?.copied);
    copy.commit(copy.status(false)?.entries)?;
    let second = project.checkout("second", "")?;
    assert!(!second.root.join("old").exists());
    assert_eq!(
        fs::read_to_string(second.root.join("new/file.txt"))?,
        "text"
    );
    Ok(())
}

#[test]
fn recreated_deleted_files_and_new_parent_safety() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("wc", "")?;
    let file = "file.txt";
    let path = copy.root.join(file);
    fs::write(&path, "base")?;
    copy.commit(vec![copy.change(file)?])?;
    let previous = fs::metadata(&path)?.modified()?;
    copy.run(Operation::Delete, vec![copy.file(file, false)?])?;
    fs::write(&path, "base")?;
    assert!(copy.change(file)?.identical_recreation());
    fs::write(&path, "edit")?;
    assert!(!copy.change(file)?.identical_recreation());
    fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(previous)?;
    let diff = copy.diff(Comparison::Working(path.clone()))?;
    assert_eq!(diff.before.as_deref(), Some(b"base".as_slice()));
    assert_eq!(diff.after.as_deref(), Some(b"edit".as_slice()));
    assert!(copy.change(file)?.recreated());
    copy.commit(vec![copy.change(file)?])?;
    assert_eq!(fs::read_to_string(&path)?, "edit");
    assert_eq!(
        copy.diff(Comparison::Working(path.clone()))?
            .before
            .as_deref(),
        Some(b"edit".as_slice())
    );
    assert_eq!(copy.file(file, false)?.state, State::Normal);
    let previous = fs::metadata(&path)?.modified()?;
    copy.run(Operation::Delete, vec![copy.file(file, false)?])?;
    fs::write(&path, "next")?;
    fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(previous)?;
    copy.run(Operation::Unstage, vec![copy.change(file)?])?;
    assert_eq!(copy.change(file)?.state, State::Modified);
    assert_eq!(fs::read_to_string(&path)?, "next");
    fs::remove_file(&path)?;
    copy.commit(vec![copy.change(file)?])?;
    assert!(copy.status(false)?.entries.is_empty());
    let parent = copy.root.join("folder");
    fs::create_dir(&parent)?;
    fs::write(parent.join(file), "base")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    copy.run(Operation::Delete, vec![copy.file("folder", false)?])?;
    fs::create_dir(&parent)?;
    fs::write(parent.join(file), "base")?;
    assert!(!copy.change("folder/file.txt")?.identical_recreation());
    assert!(copy.commit(copy.status(false)?.entries).is_err());
    assert_eq!(fs::read_to_string(parent.join(file))?, "base");
    Ok(())
}

#[test]
fn stash_clean_folder_move_and_revalidate_the_source_before_applying() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("wc", "")?;
    fs::create_dir_all(copy.root.join("original/sub"))?;
    fs::write(copy.root.join("original/sub/file"), "tracked")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    for name in ["renamed", "Original"] {
        copy.run(
            Operation::Rename { name: name.into() },
            vec![copy.file("original", false)?],
        )?;
        let changed = copy.root.join(name).join("sub/file");
        fs::write(&changed, "locally edited")?;
        assert!(copy.stash(copy.status(false)?.entries).is_err());
        assert_eq!(fs::read_to_string(&changed)?, "locally edited");
        fs::write(&changed, "tracked")?;
        let ignored = copy.root.join(name).join("notes");
        fs::write(&ignored, "unversioned")?;
        assert!(copy.stash(copy.status(false)?.entries).is_err());
        assert!(ignored.exists());
        fs::remove_file(&ignored)?;
        let id = copy.stash(copy.status(false)?.entries)?;
        assert!(copy.status(false)?.entries.is_empty());
        let summary = copy
            .stashes()?
            .into_iter()
            .find(|stash| stash.id == id)
            .context("Missing move")?;
        let selected = summary.selection_for(std::path::Path::new(name), false);
        assert_eq!(selected.len(), 2, "{summary:?}");
        assert_eq!(
            selected,
            summary.selection_for(std::path::Path::new("original"), true)
        );
        let apply = || {
            copy.run(
                Operation::Stash(StashAction::Apply {
                    id: id.clone(),
                    paths: selected.iter().cloned().collect(),
                    copy_sources: Default::default(),
                    remove_after: true,
                }),
                vec![],
            )
        };
        let original = copy.root.join("original/sub/file");
        fs::write(&original, "obstruction")?;
        assert!(apply().is_err());
        assert_eq!(fs::read_to_string(&original)?, "obstruction");
        fs::write(&original, "tracked")?;
        apply()?;
        assert_eq!(fs::read_to_string(&changed)?, "tracked");
        assert_eq!(
            copy.change(name)?.moved_from,
            Some(copy.root.join("original"))
        );
        copy.run(
            Operation::Revert { unlock: false },
            copy.status(false)?.entries,
        )?;
        assert!(copy.status(false)?.entries.is_empty());
    }
    Ok(())
}

#[test]
fn case_only_directory_move_preserves_versioned_children() -> Result<()> {
    let project = Project::new()?;
    let copy = project.checkout("wc", "")?;
    fs::create_dir(copy.root.join("folder"))?;
    fs::write(copy.root.join("folder/file.txt"), "tracked")?;
    copy.commit(copy.status(false)?.entries)?;
    copy.update(Revision::Head)?;
    copy.run(
        Operation::Rename {
            name: "Folder".into(),
        },
        vec![copy.file("folder", false)?],
    )?;
    let entries = copy.status(false)?.entries;
    ensure!(
        entries.iter().all(|entry| !entry.identical_recreation()),
        "{entries:#?}"
    );
    copy.commit(entries.clone())
        .with_context(|| format!("{entries:#?}"))?;
    let verified = project.checkout("renamed", "")?;
    assert_eq!(
        fs::read_to_string(verified.root.join("Folder/file.txt"))?,
        "tracked"
    );
    assert!(
        fs::read_dir(verified.root)?
            .any(|entry| entry.is_ok_and(|file| file.file_name() == "Folder"))
    );
    Ok(())
}

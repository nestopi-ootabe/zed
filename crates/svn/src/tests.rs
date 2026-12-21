use crate::*;
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    process::Command,
    sync::{Arc, atomic::AtomicBool},
};

struct Fixture {
    runtime: Runtime,
    directory: tempfile::TempDir,
    root: PathBuf,
    url: String,
}

impl Fixture {
    #[allow(
        clippy::disallowed_methods,
        reason = "svnadmin prepares the fixture on a synchronous test thread"
    )]
    fn new() -> Result<Self> {
        let runtime = Runtime::load()?;
        let directory = tempfile::tempdir()?;
        let repository = directory.path().join("repo");
        let root = directory.path().join("wc");
        fs::create_dir(directory.path().join("config"))?;
        let status = Command::new(Runtime::bin_dir()?.join("svnadmin.exe"))
            .arg("create")
            .arg(&repository)
            .status()?;
        ensure!(status.success(), "svnadmin create failed");
        let url = url::Url::from_directory_path(repository)
            .map_err(|()| anyhow::anyhow!("invalid test path"))?
            .to_string();
        let fixture = Self {
            runtime,
            directory,
            root,
            url,
        };
        fixture.execute(
            Operation::Checkout {
                url: fixture.url.clone(),
                revision: Revision::Head,
                include_externals: false,
            },
            vec![],
        )?;
        Ok(fixture)
    }

    fn execute(&self, operation: Operation, selection: Vec<Entry>) -> Result<Reply> {
        let mut request = Request::new(
            &self.root,
            &self.directory.path().join("storage"),
            operation,
        );
        request.config = Some(self.directory.path().join("config"));
        request.selection = selection;
        operations::execute(
            &self.runtime,
            request,
            Arc::new(AtomicBool::default()),
            |_| {},
            None,
        )
    }

    fn status(&self) -> Result<Vec<Entry>> {
        let Reply::Status(status) =
            self.execute(Operation::Status(StatusOptions::default()), vec![])?
        else {
            anyhow::bail!("No status")
        };
        Ok(status.entries)
    }

    fn entry(&self, name: &str) -> Result<Entry> {
        self.status()?
            .into_iter()
            .find(|entry| entry.path == self.root.join(name))
            .with_context(|| format!("No status for {name}"))
    }

    fn commit(&self, selected: Vec<Entry>) -> Result<Reply> {
        self.execute(
            Operation::Commit(CommitOptions {
                message: "テスト".into(),
                ..Default::default()
            }),
            selected,
        )
        .context("Committing selected files")
    }
}

#[test]
fn checkout_suggestions_are_single_safe_names() {
    assert_eq!(
        checkout_folder_name(" https://example.test/svn/%E6%97%A5%E6%9C%AC%E8%AA%9E/ ").as_deref(),
        Some("日本語")
    );
    assert_eq!(
        checkout_folder_name("svn://example.test/repo/trunk").as_deref(),
        Some("trunk")
    );
    for path in [
        "",
        "con",
        ".svn",
        "a%2Fb",
        "a%5Cb",
        "a%3Ab",
        "a%3F",
        "a%00",
        "folder%20",
        "file.",
    ] {
        assert!(
            checkout_folder_name(&format!("https://example.test/{path}")).is_none(),
            "{path}"
        );
    }
}

#[test]
fn working_copy_workflows() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::create_dir(fixture.root.join("Sources"))?;
    let path = fixture.root.join("Sources/λ@.txt");
    fs::write(&path, "a\nb\nc\n")?;
    fs::write(fixture.root.join("Sources/other.txt"), "other")?;
    fixture.commit(vec![fixture.entry("Sources/λ@.txt")?])?;
    assert_eq!(
        fixture.entry("Sources/other.txt")?.state,
        State::Unversioned
    );
    fs::write(&path, "A\nb\nc\n")?;
    let selection = vec![fixture.entry("Sources/λ@.txt")?];
    fixture.execute(
        Operation::Stash(StashAction::Create {
            message: "  ".into(),
            unlock: false,
        }),
        selection,
    )?;
    assert_eq!(fs::read_to_string(&path)?, "a\nb\nc\n");
    let Reply::Stashes { stashes, .. } =
        fixture.execute(Operation::Stash(StashAction::List), vec![])?
    else {
        anyhow::bail!("No stash")
    };
    let stash = stashes.first().context("stash missing")?;
    assert!(stash.manual);
    assert_eq!(
        stash.message,
        path.file_name().context("Missing name")?.to_string_lossy()
    );
    let id = stash.id.clone();
    fs::write(&path, "a\nb\nC\n")?;
    fixture.execute(
        Operation::Stash(StashAction::Apply {
            id,
            paths: Vec::new(),
            copy_sources: Default::default(),
            remove_after: false,
        }),
        vec![],
    )?;
    assert_eq!(fs::read_to_string(&path)?, "A\nb\nC\n");
    Ok(())
}

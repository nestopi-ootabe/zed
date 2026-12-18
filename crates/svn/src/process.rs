use crate::{
    AuthChallenge, AuthPrompt, Credentials, Progress, Reply, Request, Runtime, operations,
};
use anyhow::{Context, Result, bail, ensure};
use bincode::Options as _;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{self, BufReader, BufWriter, Read, Write},
    os::windows::process::CommandExt as _,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

const MAX_MESSAGE: u64 = 256 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
enum Input {
    Run(Box<Request>, bool),
    Authenticate(Option<Credentials>),
    Cancel,
}

#[derive(Serialize, Deserialize)]
enum Output {
    Progress(Progress),
    Authenticate(AuthChallenge),
    Done(Result<Reply, String>),
}

fn send_bounded(writer: &mut impl Write, value: &impl Serialize, limit: u64) -> Result<bool> {
    // With a limit bincode checks the whole size before writing the first byte.
    match bincode::DefaultOptions::new()
        .with_limit(limit)
        .serialize_into(&mut *writer, value)
    {
        Err(error) if matches!(*error, bincode::ErrorKind::SizeLimit) => return Ok(false),
        result => result?,
    }
    writer.flush()?;
    Ok(true)
}

fn send(writer: &mut impl Write, value: &impl Serialize) -> Result<()> {
    ensure!(
        send_bounded(writer, value, MAX_MESSAGE)?,
        "SVN message too large"
    );
    Ok(())
}

fn send_reply(writer: &mut impl Write, reply: Output, limit: u64) -> Result<()> {
    if !send_bounded(writer, &reply, limit)? {
        send(writer, &Output::Done(Err(
            "SVN result exceeds the transfer limit. Check status and history before retrying with fewer paths.".into()
        )))?;
    }
    Ok(())
}

fn receive<T: DeserializeOwned>(reader: &mut impl Read) -> Result<T> {
    bincode::DefaultOptions::new()
        .with_limit(MAX_MESSAGE)
        .deserialize_from(reader)
        .map_err(Into::into)
}

#[derive(Default)]
pub struct Job {
    cancelled: AtomicBool,
    progress: AtomicI64,
    checkout: Mutex<Option<(u64, PathBuf)>>,
    total: AtomicI64,
    running: Mutex<Option<Arc<WorkerHandle>>>,
    interactive: bool,
    challenge: Mutex<Option<(AuthChallenge, mpsc::Sender<Credentials>)>>,
}

#[derive(Clone)]
struct WorkerHandle {
    process: Arc<Mutex<Child>>,
    input: Arc<Mutex<BufWriter<ChildStdin>>>,
}

impl Job {
    pub fn interactive_transfer() -> Self {
        Self {
            interactive: true,
            ..Self::default()
        }
    }

    pub fn auth_challenge(&self) -> Option<AuthChallenge> {
        self.challenge
            .lock()
            .as_ref()
            .map(|(request, _)| request.clone())
    }

    pub fn sign_in(&self, expected: &AuthChallenge, credentials: Credentials) -> Result<()> {
        ensure!(!credentials.username.trim().is_empty(), "Enter a username");
        ensure!(
            !credentials.username.contains('\0') && !credentials.password.contains('\0'),
            "Invalid credentials"
        );
        let mut challenge = self.challenge.lock();
        ensure!(
            !self.cancelled()
                && challenge
                    .as_ref()
                    .is_some_and(|(current, _)| current == expected),
            "This sign-in request has expired"
        );
        let (_, sender) = challenge.take().context("No sign-in request")?;
        sender
            .send(credentials)
            .map_err(|_| anyhow::anyhow!("Sign-in request closed"))
    }

    fn prompt(&self, challenge: AuthChallenge) -> Option<Credentials> {
        let (sender, receiver) = mpsc::channel();
        {
            let mut pending = self.challenge.lock();
            if !self.interactive || self.cancelled() {
                return None;
            }
            *pending = Some((challenge, sender));
        }
        // Cancellation drops the sender and wakes the blocked pipe reader.
        receiver.recv().ok()
    }

    pub fn cancel(&self) -> Result<()> {
        if self.cancelled.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.challenge.lock().take();
        if let Some(running) = self.running.lock().as_ref() {
            // The request itself may be blocked on a full pipe. Keep the UI and
            // force-stop path available even if the worker never starts reading.
            let input = running.input.clone();
            let active = Arc::downgrade(running);
            std::thread::Builder::new()
                .name("svn-cancel".into())
                .spawn(move || {
                    let mut writer = input.lock();
                    // A reused worker must never receive a prior job's cancellation.
                    if active.strong_count() > 0
                        && let Err(error) = send(&mut *writer, &Input::Cancel)
                    {
                        log::warn!("Could not signal the SVN worker to cancel: {error:#}");
                    }
                })?;
        }
        Ok(())
    }

    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn force_stop(&self) -> Result<()> {
        ensure!(self.cancelled(), "Cancel the SVN operation first");
        if let Some(running) = self.running.lock().as_ref() {
            let mut process = running.process.lock();
            if process.try_wait()?.is_none() {
                process.kill().context("Could not stop the SVN worker")?;
            }
        }
        Ok(())
    }

    pub fn checkout_progress(&self) -> Option<(u64, PathBuf)> {
        self.checkout.lock().clone()
    }

    pub fn progress(&self) -> (i64, i64) {
        (
            self.progress.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }
}

struct Worker {
    handle: WorkerHandle,
    output: BufReader<ChildStdout>,
}

impl Worker {
    #[allow(
        clippy::disallowed_methods,
        reason = "This synchronous worker runs on a background thread and bincode uses blocking child pipes"
    )]
    fn spawn(executable: &Path) -> Result<Self> {
        let process = Command::new(executable)
            .arg("--svn-worker")
            .creation_flags(0x08000000)
            .current_dir(executable.parent().context("Missing installation folder")?)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Could not start Zed's SVN worker")?;
        Self::from_child(process)
    }

    fn from_child(mut process: Child) -> Result<Self> {
        let input = process.stdin.take().context("No SVN input pipe")?;
        let output = process.stdout.take().context("No SVN output pipe")?;
        Ok(Self {
            handle: WorkerHandle {
                process: Arc::new(Mutex::new(process)),
                input: Arc::new(Mutex::new(BufWriter::new(input))),
            },
            output: BufReader::new(output),
        })
    }

    fn execute(&mut self, request: Request, job: &Job) -> Result<Result<Reply, String>> {
        let result = {
            let mut writer = self.handle.input.lock();
            {
                let mut running = job.running.lock();
                if job.cancelled() {
                    return Ok(Err("Cancelled".into()));
                }
                *running = Some(Arc::new(self.handle.clone()));
            }
            send_bounded(
                &mut *writer,
                &Input::Run(Box::new(request), job.interactive),
                MAX_MESSAGE,
            )
        };
        let result = match result {
            Ok(true) => self.read(job),
            Ok(false) => Ok(Err(
                "SVN request exceeds the transfer limit. No operation started. Select fewer paths."
                    .into(),
            )),
            Err(error) => Err(error),
        };
        job.running.lock().take();
        result
    }

    fn read(&mut self, job: &Job) -> Result<Result<Reply, String>> {
        loop {
            match receive(&mut self.output)? {
                Output::Progress(Progress::Transfer(current, total)) => {
                    job.progress.store(current, Ordering::Relaxed);
                    job.total.store(total, Ordering::Relaxed);
                }
                Output::Progress(Progress::Checkout { received, path, .. }) => {
                    *job.checkout.lock() = Some((received, path));
                }
                Output::Authenticate(challenge) => {
                    let response = job.prompt(challenge);
                    send(
                        &mut *self.handle.input.lock(),
                        &Input::Authenticate(response),
                    )?;
                }
                Output::Done(result) => return Ok(result),
            }
        }
    }
}

pub struct Backend {
    root: PathBuf,
    executable: PathBuf,
    worker: Mutex<Option<Worker>>,
    suspend_requested: AtomicBool,
}

impl Backend {
    pub fn new(root: PathBuf) -> Result<Self> {
        Ok(Self::with_executable(root, std::env::current_exe()?))
    }

    pub fn with_executable(root: PathBuf, executable: PathBuf) -> Self {
        Self {
            root,
            executable,
            worker: Mutex::default(),
            suspend_requested: AtomicBool::default(),
        }
    }

    pub fn execute(&self, request: Request, job: &Job) -> Result<Reply> {
        ensure!(request.root == self.root, "Working copy changed");
        let mut worker = self.worker.lock();
        ensure!(!job.cancelled.load(Ordering::Acquire), "Cancelled");
        if worker.is_none() {
            *worker = Some(Worker::spawn(&self.executable)?);
        }
        let active = worker.as_mut().context("No SVN worker")?;
        let mutating = request.operation.mutates();
        let result = match active.execute(request, job) {
            Ok(result) => result.map_err(anyhow::Error::msg),
            Err(error) => {
                let status = active
                    .handle
                    .process
                    .lock()
                    .try_wait()
                    .context("Checking SVN worker")?;
                worker.take();
                // A lost reply can follow a successful server-side commit.
                if mutating {
                    bail!(
                        "SVN connection lost ({status:?}). Check the log and working copy before retrying. {error:#}"
                    );
                }
                bail!("SVN worker disconnected ({status:?}). {error:#}");
            }
        };
        drop(worker);
        if self.suspend_requested.load(Ordering::Acquire) {
            self.suspend();
        }
        result
    }

    pub fn suspend(&self) {
        self.suspend_requested.store(true, Ordering::Release);
        if let Some(mut worker) = self.worker.try_lock() {
            self.suspend_requested.store(false, Ordering::Release);
            worker.take();
        }
    }
}

pub fn run_worker() -> Result<()> {
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("svn-commands".into())
        .spawn(move || {
            let mut input = io::stdin().lock();
            let mut cancel = Arc::new(AtomicBool::default());
            let mut answers = None;
            while let Ok(command) = receive::<Input>(&mut input) {
                match command {
                    Input::Run(request, interactive) => {
                        cancel = Arc::new(AtomicBool::default());
                        let (reply, waiting) = mpsc::channel::<Option<Credentials>>();
                        answers = interactive.then_some(reply);
                        let prompt = interactive.then(|| {
                            let cancelled = cancel.clone();
                            Box::new(move |challenge| {
                                if cancelled.load(Ordering::Acquire)
                                    || send(
                                        &mut io::stdout().lock(),
                                        &Output::Authenticate(challenge),
                                    )
                                    .is_err()
                                {
                                    return None;
                                }
                                waiting.recv().ok().flatten()
                            }) as AuthPrompt
                        });
                        if sender.send((request, cancel.clone(), prompt)).is_err() {
                            return;
                        }
                    }
                    Input::Authenticate(credentials) => {
                        if let Some(answers) = &answers
                            && answers.send(credentials).is_err()
                        {
                            cancel.store(true, Ordering::Release);
                        }
                    }
                    Input::Cancel => {
                        cancel.store(true, Ordering::Release);
                        answers = None;
                    }
                }
            }
            cancel.store(true, Ordering::Release);
        })?;
    let mut runtime = None;
    for (request, cancel, prompt) in receiver {
        let last_transfer = std::cell::Cell::new(Instant::now());
        let last_checkout = std::cell::Cell::new(Instant::now());
        let interrupted = cancel.clone();
        let progress = move |event| {
            let (last, force) = match event {
                Progress::Transfer(..) => (&last_transfer, false),
                Progress::Checkout {
                    received,
                    completed,
                    ..
                } => (&last_checkout, received == 1 || completed),
            };
            if force || last.get().elapsed() >= Duration::from_millis(100) {
                last.set(Instant::now());
                if send(&mut io::stdout().lock(), &Output::Progress(event)).is_err() {
                    interrupted.store(true, Ordering::Release);
                }
            }
        };
        let result = (|| {
            if runtime.is_none() {
                runtime = Some(Runtime::load()?);
            }
            let runtime = runtime.as_ref().context("SVN runtime unavailable")?;
            operations::execute(runtime, *request, cancel, progress, prompt)
        })()
        .map_err(|error| format!("{error:#}"));
        let mut output = BufWriter::new(io::stdout().lock());
        send_reply(&mut output, Output::Done(result), MAX_MESSAGE)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "The fixture must be a subprocess with a real Windows pipe"
    )]
    fn force_stop_during_request_write() -> Result<()> {
        const FIXTURE: &str = "ZED_SVN_STALLED_PIPE_TEST";
        if std::env::var_os(FIXTURE).is_some() {
            std::thread::sleep(Duration::from_secs(10));
            return Ok(());
        }
        let process = Command::new(std::env::current_exe()?)
            .args(["--exact", "process::tests::force_stop_during_request_write"])
            .env(FIXTURE, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut worker = Worker::from_child(process)?;
        let job = Job::default();
        let request = Request::new(
            Path::new("."),
            Path::new("."),
            crate::Operation::WriteGlobalIgnores {
                fingerprint: String::new(),
                patterns: Some("x".repeat(1024 * 1024)),
            },
        );
        let start = Instant::now();
        std::thread::scope(|scope| -> Result<()> {
            let writing = scope.spawn(|| worker.execute(request, &job));
            while job.running.lock().is_none() {
                ensure!(!writing.is_finished() && start.elapsed() < Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(5));
            }
            job.cancel()?;
            job.force_stop()?;
            assert!(writing.join().is_ok_and(|result| result.is_err()));
            Ok(())
        })?;
        assert!(job.running.lock().is_none());
        assert!(start.elapsed() < Duration::from_secs(8));
        Ok(())
    }

    #[test]
    fn oversized_messages_preserve_the_next_request_and_reply() -> Result<()> {
        let mut output = Vec::new();
        assert!(!send_bounded(&mut output, &"too large", 2)?);
        assert!(output.is_empty());
        send_reply(
            &mut output,
            Output::Done(Ok(Reply::Completed("x".repeat(1024)))),
            32,
        )?;
        send_reply(
            &mut output,
            Output::Done(Ok(Reply::Status(Default::default()))),
            MAX_MESSAGE,
        )?;
        let mut input = output.as_slice();
        assert!(
            matches!(receive(&mut input)?, Output::Done(Err(error)) if error.contains("transfer limit"))
        );
        assert!(matches!(
            receive(&mut input)?,
            Output::Done(Ok(Reply::Status(_)))
        ));
        assert!(input.is_empty());
        Ok(())
    }
}

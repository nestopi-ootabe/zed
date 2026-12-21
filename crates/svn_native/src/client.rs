use crate::{
    ffi::{self, Apr, Error, Pointer, Rev, Svn, Text},
    *,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{Mutex, MutexGuard},
    time::Instant,
};
use std::{
    ffi::{CStr, CString},
    path::Path,
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

static ACTIVE: Mutex<()> = Mutex::new(());

enum CopyDestination<'a> {
    Repository(&'a str),
    WorkingCopy(&'a Path),
}

pub struct Runtime {
    svn: Svn,
    apr: Apr,
    pool: Pointer,
    _exclusive: MutexGuard<'static, ()>,
}

struct Pool<'runtime> {
    runtime: &'runtime Runtime,
    raw: Pointer,
}

impl Drop for Pool<'_> {
    fn drop(&mut self) {
        unsafe { (self.runtime.apr.apr_pool_destroy)(self.raw) };
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            (self.apr.apr_pool_destroy)(self.pool);
            (self.apr.apr_terminate)();
        }
    }
}

unsafe fn string(text: Text) -> String {
    if text.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned()
}

unsafe fn optional_path(text: Text) -> Option<PathBuf> {
    (!text.is_null()).then(|| PathBuf::from(unsafe { string(text) }.replace('/', "\\")))
}

unsafe fn bytes(data: *const ffi::StringData) -> Vec<u8> {
    match unsafe { data.as_ref() } {
        Some(data) if data.len > 0 => {
            unsafe { std::slice::from_raw_parts(data.data.cast(), data.len) }.to_vec()
        }
        _ => Vec::new(),
    }
}

unsafe fn describe(svn: &Svn, mut error: Error) -> String {
    let mut parts = Vec::new();
    while let Some(detail) = unsafe { error.as_ref() } {
        let mut buffer = [0; 1024];
        let message = if detail.message.is_null() {
            unsafe { (svn.svn_strerror)(detail.code, buffer.as_mut_ptr(), buffer.len()) }
        } else {
            detail.message
        };
        parts.push(format!("E{:06} {}", detail.code, unsafe {
            string(message)
        }));
        error = detail.child;
    }
    parts.dedup();
    parts.join("\n")
}

impl Runtime {
    pub fn bin_dir() -> Result<PathBuf> {
        let executable = std::env::current_exe()?;
        let mut directory = executable.parent().context("No executable directory")?;
        let test = executable
            .file_stem()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("svn_native-") || name.starts_with("svn-"));
        if test && directory.ends_with("deps") {
            directory = directory.parent().context("No test target directory")?;
        }
        // Cargo can run unit tests from <profile>/build/<package>/<hash>/out.
        if test
            && directory.ends_with("out")
            && let Some(build) = directory.ancestors().nth(3)
            && build.ends_with("build")
            && let Some(profile) = build.parent()
        {
            directory = profile;
        }
        Ok(directory.join("svn/bin"))
    }

    pub fn load() -> Result<Self> {
        let exclusive = ACTIVE
            .try_lock()
            .map_err(|_| anyhow::anyhow!("An SVN runtime is already active"))?;
        let location = Self::bin_dir()?;
        let apr = Apr::load(&location, &["libapr-1.dll"])?;
        let svn = Svn::load(
            &location,
            &[
                "libsvn_client-1.dll",
                "libsvn_subr-1.dll",
                "libsvn_ra-1.dll",
                "libsvn_diff-1.dll",
                "libsvn_wc-1.dll",
            ],
        )?;
        unsafe {
            let version = (svn.svn_subr_version)()
                .as_ref()
                .context("Missing Subversion version")?;
            ensure!(
                version.major == 1 && version.minor >= 14,
                "Requires Subversion 1.14+"
            );
            ensure!((apr.apr_initialize)() == 0, "Could not initialize APR");
            let error = (svn.svn_dso_initialize2)();
            if !error.is_null() {
                let failure = describe(&svn, error);
                (svn.svn_error_clear)(error);
                (apr.apr_terminate)();
                bail!("{failure}");
            }
            let pool = (svn.svn_pool_create_ex)(null_mut(), null_mut());
            ensure!(!pool.is_null(), "Could not allocate APR pool");
            let runtime = Self {
                svn,
                apr,
                pool,
                _exclusive: exclusive,
            };
            (runtime.svn.svn_utf_initialize2)(0, runtime.pool);
            runtime.check((runtime.svn.svn_ra_initialize)(runtime.pool))?;
            Ok(runtime)
        }
    }

    pub fn version(&self) -> String {
        let version = unsafe { &*(self.svn.svn_subr_version)() };
        format!("{}.{}.{}", version.major, version.minor, version.patch)
    }

    pub fn config_path(&self, config: Option<&Path>) -> Result<PathBuf> {
        let pool = self.pool();
        let directory = config
            .map(|path| self.path(path, pool.raw))
            .transpose()?
            .unwrap_or(null());
        let mut path = null();
        unsafe {
            self.check((self.svn.svn_config_get_user_config_path)(
                &mut path,
                directory,
                c"config".as_ptr(),
                pool.raw,
            ))?;
            optional_path(path)
                .filter(|path| path.is_absolute())
                .context("No Subversion user configuration folder")
        }
    }

    fn check(&self, error: Error) -> Result<()> {
        if !error.is_null() {
            let description = unsafe { describe(&self.svn, error) };
            unsafe { (self.svn.svn_error_clear)(error) };
            bail!("{description}")
        }
        Ok(())
    }

    fn pool(&self) -> Pool<'_> {
        Pool {
            runtime: self,
            raw: unsafe { (self.svn.svn_pool_create_ex)(self.pool, null_mut()) },
        }
    }

    pub fn client(
        &self,
        config: Option<&Path>,
        credentials: Option<&Credentials>,
        cancel: Arc<AtomicBool>,
        progress: impl Fn(Progress) + 'static,
    ) -> Result<Client<'_>> {
        let pool = self.pool();
        let hooks = Rc::new(Hooks {
            runtime: self,
            cancel,
            defer_cancel: Cell::new(false),
            deadline: Cell::new(None),
            authentication: RefCell::new(None),
            progress: Box::new(progress),
            checkout_count: Cell::new(None),
            notifications: RefCell::default(),
            message: RefCell::default(),
        });
        let baton = Rc::as_ptr(&hooks).cast_mut().cast();
        let mut settings = null_mut();
        let mut context = null_mut();
        let directory = match config {
            Some(path) => self.path(path, pool.raw)?,
            None => null(),
        };
        unsafe {
            self.check((self.svn.svn_config_get_config)(
                &mut settings,
                directory,
                pool.raw,
            ))?;
            self.check((self.svn.svn_client_create_context2)(
                &mut context,
                settings,
                pool.raw,
            ))?;
            let settings = (self.apr.apr_hash_get)(settings, c"config".as_ptr(), -1);
            let username = credentials
                .map(|value| self.duplicate(&value.username, pool.raw))
                .transpose()?
                .unwrap_or(null());
            let password = credentials
                .map(|value| self.duplicate(&value.password, pool.raw))
                .transpose()?
                .unwrap_or(null());
            self.check((self.svn.svn_cmdline_create_auth_baton2)(
                &mut (*context).auth,
                1,
                username,
                password,
                directory,
                credentials.is_some() as i32,
                0,
                0,
                0,
                0,
                0,
                settings,
                cancelled,
                baton,
                pool.raw,
            ))?;
            (*context).cancel = Some(cancelled);
            (*context).cancel_baton = baton;
            (*context).notify = Some(notified);
            (*context).notify_baton = baton;
            (*context).progress = Some(progressed);
            (*context).progress_baton = baton;
            (*context).log = Some(log_message);
            (*context).log_baton = baton;
        }
        Ok(Client {
            runtime: self,
            _pool: pool,
            hooks,
            context,
        })
    }

    fn duplicate(&self, value: &str, pool: Pointer) -> Result<Text> {
        let value = CString::new(value)?;
        Ok(unsafe { (self.apr.apr_pstrdup)(pool, value.as_ptr()) })
    }

    fn path(&self, path: &Path, pool: Pointer) -> Result<Text> {
        ensure!(
            path.is_absolute(),
            "Expected absolute path: {}",
            path.display()
        );
        let path = path
            .to_str()
            .context("Path cannot be represented in UTF-8")?;
        let path = path
            .strip_prefix(r"\\?\UNC\")
            .map(|rest| format!(r"\\{rest}"))
            .unwrap_or_else(|| path.strip_prefix(r"\\?\").unwrap_or(path).to_owned());
        let value = CString::new(path.replace('\\', "/"))?;
        let mut result = null();
        self.check(unsafe {
            (self.svn.svn_dirent_canonicalize_safe)(
                &mut result,
                null_mut(),
                value.as_ptr(),
                pool,
                pool,
            )
        })?;
        Ok(result)
    }

    fn url(&self, url: &str, pool: Pointer) -> Result<Text> {
        ensure!(url.contains("://"), "Expected a repository URL");
        let value = CString::new(url)?;
        let mut result = null();
        self.check(unsafe {
            (self.svn.svn_uri_canonicalize_safe)(
                &mut result,
                null_mut(),
                value.as_ptr(),
                pool,
                pool,
            )
        })?;
        Ok(result)
    }

    fn target(&self, path_or_url: &str, pool: Pointer) -> Result<Text> {
        if path_or_url.contains("://") {
            self.url(path_or_url, pool)
        } else {
            self.path(Path::new(path_or_url), pool)
        }
    }

    fn array<T>(&self, pointers: impl IntoIterator<Item = *const T>, pool: Pointer) -> Pointer {
        unsafe {
            let array = (self.apr.apr_array_make)(pool, 1, size_of::<*const T>() as i32);
            for pointer in pointers {
                (self.apr.apr_array_push)(array)
                    .cast::<*const T>()
                    .write(pointer);
            }
            array
        }
    }

    fn paths(&self, paths: &[PathBuf], pool: Pointer) -> Result<Pointer> {
        ensure!(!paths.is_empty(), "No targets selected");
        let paths = paths
            .iter()
            .map(|path| self.path(path, pool))
            .collect::<Result<Vec<_>>>()?;
        Ok(self.array(paths, pool))
    }
}

struct Hooks<'runtime> {
    runtime: &'runtime Runtime,
    cancel: Arc<AtomicBool>,
    defer_cancel: Cell<bool>,
    deadline: Cell<Option<Instant>>,
    authentication: RefCell<Option<Authentication>>,
    progress: Box<dyn Fn(Progress)>,
    checkout_count: Cell<Option<u64>>,
    notifications: RefCell<Vec<Notification>>,
    message: RefCell<Option<CString>>,
}

struct Authentication {
    prompt: AuthPrompt,
    attempts: std::collections::BTreeMap<String, u8>,
}

unsafe extern "C" fn prompt_credentials(
    output: *mut *mut ffi::SimpleCredential,
    baton: Pointer,
    realm: Text,
    username: Text,
    _: i32,
    pool: Pointer,
) -> Error {
    let hooks = unsafe { &*baton.cast::<Hooks>() };
    let runtime = hooks.runtime;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
        let mut state = hooks.authentication.borrow_mut();
        let state = state.as_mut().context("No authentication dialog")?;
        let realm = unsafe { string(realm) };
        ensure!(
            !realm.is_empty() && realm.len() <= 4096,
            "Invalid authentication realm"
        );
        let attempt = state.attempts.entry(realm.clone()).or_default();
        ensure!(*attempt < 3, "Authentication retry limit reached");
        *attempt += 1;
        let credentials = (state.prompt)(AuthChallenge {
            realm,
            username: unsafe { string(username) },
            attempt: *attempt,
        })
        .context("Authentication cancelled")?;
        ensure!(
            !credentials.username.trim().is_empty() && !hooks.cancel.load(Ordering::Relaxed),
            "Authentication cancelled"
        );
        let credential = ffi::SimpleCredential {
            username: runtime.duplicate(&credentials.username, pool)?,
            password: runtime.duplicate(&credentials.password, pool)?,
            may_save: 0,
        };
        unsafe {
            let pointer = (runtime.apr.apr_palloc)(pool, size_of::<ffi::SimpleCredential>())
                .cast::<ffi::SimpleCredential>();
            ensure!(!pointer.is_null(), "No memory for Subversion credentials");
            pointer.write(credential);
            *output = pointer;
        }
        Ok(())
    }));
    if matches!(result, Ok(Ok(()))) {
        null_mut()
    } else {
        unsafe {
            (runtime.svn.svn_error_create)(
                200015,
                null_mut(),
                c"Sign-in cancelled or retry limit reached".as_ptr(),
            )
        }
    }
}

// Batons are valid only during the synchronous client calls below. All strings,
// arrays and hash contents returned to Rust are copied before their pool expires.
unsafe extern "C" fn cancelled(baton: Pointer) -> Error {
    let hooks = unsafe { &*baton.cast::<Hooks>() };
    if !hooks.defer_cancel.get()
        && (hooks.cancel.load(Ordering::Relaxed)
            || hooks
                .deadline
                .get()
                .is_some_and(|deadline| Instant::now() >= deadline))
    {
        unsafe { (hooks.runtime.svn.svn_error_create)(200015, null_mut(), c"Cancelled".as_ptr()) }
    } else {
        null_mut()
    }
}

unsafe extern "C" fn progressed(current: i64, total: i64, baton: Pointer, _: Pointer) {
    let hooks = unsafe { &*baton.cast::<Hooks>() };
    report_progress(hooks, Progress::Transfer(current, total));
}

fn report_progress(hooks: &Hooks<'_>, event: Progress) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (hooks.progress)(event))).is_err() {
        hooks.cancel.store(true, Ordering::Relaxed);
    }
}

unsafe extern "C" fn notified(baton: Pointer, notification: *const ffi::Notify, _: Pointer) {
    let hooks = unsafe { &*baton.cast::<Hooks>() };
    let notification = unsafe { &*notification };
    let error = (!notification.error.is_null())
        .then(|| unsafe { describe(&hooks.runtime.svn, notification.error) });
    let path = unsafe { optional_path(notification.path) }.unwrap_or_default();
    let error = error.or_else(|| {
        matches!(notification.action, 5 | 7 | 23 | 24 | 40 | 42..=44 | 62..=68 | 70 | 77).then(
            || {
                format!(
                    "SVN skipped or failed to process {} (event {})",
                    path.display(),
                    notification.action
                )
            },
        )
    });
    if let Some(count) = hooks.checkout_count.get()
        && error.is_none()
    {
        // Successful checkout notifications can number in the millions. Keep
        // only the counter and the current path (update_add / update_completed).
        if matches!(notification.action, 9 | 11) {
            let received = count.saturating_add(u64::from(notification.action == 9));
            hooks.checkout_count.set(Some(received));
            report_progress(
                hooks,
                Progress::Checkout {
                    received,
                    path,
                    completed: notification.action == 11,
                },
            );
        }
        return;
    }
    hooks.notifications.borrow_mut().push(Notification {
        action: notification.action,
        path,
        error,
        changed: matches!(notification.content_state, 5..=7)
            || matches!(notification.prop_state, 5..=7),
        conflict: notification.action == 39
            || notification.content_state == 7
            || notification.prop_state == 7,
    });
}

unsafe extern "C" fn log_message(
    message: *mut Text,
    file: *mut Text,
    _: Pointer,
    baton: Pointer,
    pool: Pointer,
) -> Error {
    let hooks = unsafe { &*baton.cast::<Hooks>() };
    unsafe {
        *message = hooks
            .message
            .borrow()
            .as_ref()
            .map(|message| (hooks.runtime.apr.apr_pstrdup)(pool, message.as_ptr()))
            .unwrap_or(null());
        *file = null();
    }
    null_mut()
}

pub struct Client<'runtime> {
    runtime: &'runtime Runtime,
    _pool: Pool<'runtime>,
    hooks: Rc<Hooks<'runtime>>,
    context: *mut ffi::Context,
}

fn state(value: i32) -> State {
    match value {
        0 | 1 => State::None,
        2 => State::Unversioned,
        3 => State::Normal,
        4 => State::Added,
        5 => State::Missing,
        6 => State::Deleted,
        7 => State::Replaced,
        8 => State::Modified,
        9 => State::Merged,
        10 => State::Conflicted,
        11 => State::Ignored,
        12 => State::Obstructed,
        13 => State::External,
        _ => State::Incomplete,
    }
}

unsafe fn lock(value: *const ffi::LockData) -> Option<Lock> {
    unsafe {
        value.as_ref().map(|lock| Lock {
            token: string(lock.token),
            owner: string(lock.owner),
            comment: string(lock.comment),
            created_micros: lock.creation_date,
        })
    }
}

struct StatusBatch<'runtime> {
    runtime: &'runtime Runtime,
    entries: Vec<Entry>,
    limit: Option<(usize, Instant)>,
    truncated: bool,
}

unsafe extern "C" fn status_receiver(
    baton: Pointer,
    _: Text,
    status: *const ffi::Status,
    _: Pointer,
) -> Error {
    unsafe {
        let status = &*status;
        let batch = &mut *baton.cast::<StatusBatch>();
        if let Some((limit, deadline)) = batch.limit
            && (batch.entries.len() >= limit || Instant::now() >= deadline)
        {
            batch.truncated = true;
            return (batch.runtime.svn.svn_error_create)(
                200015,
                null_mut(),
                c"Preview limit reached".as_ptr(),
            );
        }
        let path = optional_path(status.local_abspath).unwrap_or_default();
        let versioned = status.versioned != 0;
        let state_value = state(status.node_status);
        batch.entries.push(Entry {
            directory: status.kind == 2 || (status.kind == 3 && path.is_dir()),
            path,
            versioned,
            state: state_value,
            text: state(status.text_status),
            properties: state(status.prop_status),
            conflict: (status.conflicted != 0).then_some(ConflictKind::Unknown),
            switched: status.switched != 0,
            external: status.external != 0 || state_value == State::External,
            copied: status.copied != 0,
            copy_from: None,
            sparse: status.kind == 2 && versioned && status.depth != 3,
            revision: status.revision,
            repository_path: string(status.repos_relpath),
            repository_root: string(status.repos_root_url),
            changelist: string(status.changelist),
            moved_from: optional_path(status.moved_from),
            moved_to: optional_path(status.moved_to),
            local_lock: lock(status.lock),
            remote_lock: lock(status.repos_lock),
            remote_checked: false,
            invalid_local_lock: false,
            incoming: state(status.repos_node_status),
            stamp: None,
            omitted_children: None,
            content_matches_base: None,
        });
    }
    null_mut()
}

unsafe extern "C" fn info_receiver(
    baton: Pointer,
    _: Text,
    info: *const ffi::InfoData,
    _: Pointer,
) -> Error {
    unsafe {
        let info = &*info;
        let working = info.working_copy.as_ref();
        *baton.cast::<Option<Info>>() = Some(Info {
            url: string(info.url),
            revision: info.revision,
            repository_root: string(info.root),
            repository_uuid: string(info.uuid),
            directory: info.kind == 2,
            last_changed: info.last_changed,
            copy_from: working
                .filter(|entry| !entry.copy_from_url.is_null())
                .map(|entry| (string(entry.copy_from_url), entry.copy_from_revision)),
            working_copy_root: working.and_then(|entry| optional_path(entry.root)),
        });
    }
    null_mut()
}

struct Receiver<'runtime, T> {
    runtime: &'runtime Runtime,
    result: T,
}

unsafe fn hash(
    apr: &Apr,
    values: Pointer,
    pool: Pointer,
    mut process: impl FnMut(String, Pointer),
) {
    if values.is_null() {
        return;
    }
    let mut cursor = unsafe { (apr.apr_hash_first)(pool, values) };
    while !cursor.is_null() {
        let mut key = null();
        let mut value = null_mut();
        unsafe {
            (apr.apr_hash_this)(cursor, &mut key, null_mut(), &mut value);
            process(string(key), value);
            cursor = (apr.apr_hash_next)(cursor);
        }
    }
}

unsafe fn rev_prop(apr: &Apr, values: Pointer, key: &CStr) -> String {
    if values.is_null() {
        return String::new();
    }
    let value = unsafe { (apr.apr_hash_get)(values, key.as_ptr(), -1) };
    String::from_utf8_lossy(&unsafe { bytes(value.cast()) }).into_owned()
}

unsafe extern "C" fn log_receiver(baton: Pointer, log: *const ffi::Log, pool: Pointer) -> Error {
    unsafe {
        let log = &*log;
        let receiver = &mut *baton.cast::<Receiver<Vec<LogEntry>>>();
        let apr = &receiver.runtime.apr;
        let mut paths = Vec::new();
        hash(apr, log.paths, pool, |path, value| {
            let change = &*value.cast::<ffi::ChangedPath>();
            paths.push(LogPath {
                path,
                action: char::from(change.action),
                directory: change.kind == 2,
                copy_from: (!change.copy_from.is_null())
                    .then(|| (string(change.copy_from), change.copy_revision)),
            });
        });
        paths.sort_by(|left, right| left.path.cmp(&right.path));
        receiver.result.push(LogEntry {
            revision: log.revision,
            date: rev_prop(apr, log.revprops, c"svn:date"),
            author: rev_prop(apr, log.revprops, c"svn:author"),
            message: rev_prop(apr, log.revprops, c"svn:log"),
            paths,
        });
    }
    null_mut()
}

struct Annotations {
    lines: Vec<Annotation>,
    remaining: usize,
}

unsafe extern "C" fn blame_receiver(
    baton: Pointer,
    line: i64,
    revision: i32,
    props: Pointer,
    _: i32,
    _: Pointer,
    _: Text,
    data: *const ffi::StringData,
    _: i32,
    _: Pointer,
) -> Error {
    unsafe {
        let receiver = &mut *baton.cast::<Receiver<Annotations>>();
        let apr = &receiver.runtime.apr;
        let author = rev_prop(apr, props, c"svn:author");
        let date = rev_prop(apr, props, c"svn:date");
        let size = size_of::<Annotation>()
            .saturating_add(author.len())
            .saturating_add(date.len())
            .saturating_add(data.as_ref().map_or(0, |text| text.len));
        let Some(remaining) = receiver.result.remaining.checked_sub(size) else {
            return (receiver.runtime.svn.svn_error_create)(
                200015,
                null_mut(),
                c"File too large to annotate with SVN Blame".as_ptr(),
            );
        };
        receiver.result.remaining = remaining;
        receiver.result.lines.push(Annotation {
            line,
            revision,
            text: bytes(data),
            author,
            date,
        });
    }
    null_mut()
}

unsafe extern "C" fn property_receiver(
    baton: Pointer,
    _: Text,
    props: Pointer,
    _: Pointer,
    pool: Pointer,
) -> Error {
    unsafe {
        let receiver = &mut *baton.cast::<Receiver<Properties>>();
        hash(&receiver.runtime.apr, props, pool, |key, value| {
            receiver.result.insert(key, bytes(value.cast()));
        });
    }
    null_mut()
}

unsafe extern "C" fn ignore_receiver(
    baton: Pointer,
    _: Text,
    props: Pointer,
    inherited: Pointer,
    _: Pointer,
) -> Error {
    unsafe {
        let receiver = &mut *baton.cast::<Receiver<Vec<String>>>();
        let mut collect = |properties| {
            let value = rev_prop(&receiver.runtime.apr, properties, c"svn:global-ignores");
            receiver.result.extend(
                value
                    .split(['\n', '\r'])
                    .filter(|line| !line.is_empty())
                    .map(str::to_owned),
            );
        };
        collect(props);
        if let Some(array) = inherited
            .cast::<ffi::Array>()
            .as_ref()
            .filter(|array| array.count > 0)
        {
            let entries = std::slice::from_raw_parts(
                array.elements.cast::<*const ffi::InheritedProperties>(),
                array.count as usize,
            );
            for entry in entries {
                if let Some(item) = entry.as_ref() {
                    collect(item.properties);
                }
            }
        }
    }
    null_mut()
}

pub struct IgnoreMatcher<'runtime> {
    pool: Pool<'runtime>,
    patterns: Pointer,
}

impl IgnoreMatcher<'_> {
    pub fn matches(&self, name: &std::ffi::OsStr) -> Result<bool> {
        let name = CString::new(name.to_str().context("Filename is not valid Unicode")?)?;
        Ok(unsafe {
            (self.pool.runtime.svn.svn_wc_match_ignore_list)(
                name.as_ptr(),
                self.patterns,
                self.pool.raw,
            )
        } != 0)
    }
}

struct Output<'runtime> {
    runtime: &'runtime Runtime,
    consume: &'runtime mut dyn FnMut(&[u8]) -> bool,
}

unsafe extern "C" fn write_bytes(baton: Pointer, data: Text, len: *mut usize) -> Error {
    unsafe {
        let output = &mut *baton.cast::<Output>();
        if *len == 0 {
            return null_mut();
        }
        let data = std::slice::from_raw_parts(data.cast(), *len);
        let accepted =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (output.consume)(data)));
        if !matches!(accepted, Ok(true)) {
            return (output.runtime.svn.svn_error_create)(
                200004,
                null_mut(),
                if accepted.is_err() {
                    c"Cannot read SVN contents".as_ptr()
                } else {
                    c"File exceeds size limit".as_ptr()
                },
            );
        }
    }
    null_mut()
}

unsafe extern "C" fn committed(info: *const ffi::CommitInfo, baton: Pointer, _: Pointer) -> Error {
    unsafe {
        let result = &mut *baton.cast::<CommitResult>();
        result.revision = Some((*info).revision);
        result.warning = (!(*info).warning.is_null()).then(|| string((*info).warning));
    }
    null_mut()
}

impl Client<'_> {
    pub fn enable_transfer_prompt(
        &mut self,
        config: Option<&Path>,
        prompt: AuthPrompt,
    ) -> Result<()> {
        let runtime = self.runtime;
        let pool = self._pool.raw;
        let native = &runtime.svn;
        let providers = unsafe {
            let settings =
                (runtime.apr.apr_hash_get)((*self.context).config, c"config".as_ptr(), -1);
            let mut providers = null_mut();
            runtime.check((native.svn_auth_get_platform_specific_client_providers)(
                &mut providers,
                settings,
                pool,
            ))?;
            providers
        };
        self.hooks.authentication.replace(Some(Authentication {
            prompt,
            attempts: Default::default(),
        }));
        let baton = Rc::as_ptr(&self.hooks).cast_mut().cast();
        // Keep platform and file providers ahead of the UI, and never prompt for
        // certificate exceptions or supply a default password to other realms.
        unsafe {
            let next = || (runtime.apr.apr_array_push)(providers).cast::<Pointer>();
            (native.svn_auth_get_simple_provider2)(next(), None, null_mut(), pool);
            (native.svn_auth_get_username_provider)(next(), pool);
            (native.svn_auth_get_ssl_server_trust_file_provider)(next(), pool);
            (native.svn_auth_get_ssl_client_cert_file_provider)(next(), pool);
            (native.svn_auth_get_ssl_client_cert_pw_file_provider2)(next(), None, null_mut(), pool);
            (native.svn_auth_get_simple_prompt_provider)(
                next(),
                prompt_credentials,
                baton,
                2,
                pool,
            );
            let mut auth = null_mut();
            (native.svn_auth_open)(&mut auth, providers, pool);
            for key in [c"svn:auth:no-auth-cache", c"svn:auth:dont-store-passwords"] {
                (native.svn_auth_set_parameter)(auth, key.as_ptr(), c"".as_ptr().cast_mut().cast());
            }
            if let Some(config) = config {
                let path = runtime.path(config, pool)?;
                (native.svn_auth_set_parameter)(
                    auth,
                    c"svn:auth:config-dir".as_ptr(),
                    path.cast_mut().cast(),
                );
            }
            (*self.context).auth = auth;
        }
        Ok(())
    }

    pub fn ignore_matcher(&self, patterns: &[String]) -> Result<IgnoreMatcher<'_>> {
        let pool = self.runtime.pool();
        let values = patterns
            .iter()
            .map(|value| self.runtime.duplicate(value, pool.raw))
            .collect::<Result<Vec<_>>>()?;
        let patterns = self.runtime.array(values, pool.raw);
        Ok(IgnoreMatcher { pool, patterns })
    }

    pub fn inherited_ignores(&mut self, directory: &Path) -> Result<Vec<String>> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let path = runtime.path(directory, pool.raw)?;
        let revision = Rev::from(Revision::Working);
        let mut receiver = Receiver {
            runtime,
            result: Vec::<String>::new(),
        };
        runtime.check(unsafe {
            (runtime.svn.svn_client_proplist4)(
                path,
                &revision,
                &revision,
                0,
                null_mut(),
                1,
                ignore_receiver,
                (&raw mut receiver).cast(),
                self.context,
                pool.raw,
            )
        })?;
        Ok(receiver.result)
    }

    pub fn default_ignores(&mut self) -> Result<Vec<String>> {
        let pool = self.runtime.pool();
        let mut array = null();
        unsafe {
            self.runtime
                .check((self.runtime.svn.svn_wc_get_default_ignores)(
                    &mut array,
                    (*self.context).config,
                    pool.raw,
                ))?;
            let Some(array) = array.as_ref().filter(|array| array.count > 0) else {
                return Ok(Vec::new());
            };
            let patterns =
                std::slice::from_raw_parts(array.elements.cast::<Text>(), array.count as usize);
            Ok(patterns.iter().map(|pattern| string(*pattern)).collect())
        }
    }

    pub fn list(&mut self, url: &str, revision: Revision) -> Result<Vec<(String, bool)>> {
        unsafe extern "C" fn receiver(
            baton: Pointer,
            path: Text,
            kind: *const i32,
            _: Pointer,
            _: Text,
            _: Text,
            _: Text,
            _: Pointer,
        ) -> Error {
            unsafe { (*baton.cast::<Vec<(String, bool)>>()).push((string(path), *kind == 2)) };
            null_mut()
        }
        let pool = self.runtime.pool();
        let url = self.runtime.url(url, pool.raw)?;
        let revision = Rev::from(revision);
        let mut entries: Vec<(String, bool)> = Vec::new();
        self.runtime.check(unsafe {
            (self.runtime.svn.svn_client_list4)(
                url,
                &revision,
                &revision,
                null_mut(),
                Depth::Infinity as i32,
                1,
                0,
                0,
                receiver,
                (&raw mut entries).cast(),
                self.context,
                pool.raw,
            )
        })?;
        Ok(entries)
    }

    pub fn check_cancelled(&self) -> Result<()> {
        ensure!(
            self.hooks.defer_cancel.get() || !self.hooks.cancel.load(Ordering::Relaxed),
            "Cancelled"
        );
        Ok(())
    }

    pub fn defer_cancellation<T>(
        &mut self,
        transaction: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        self.check_cancelled()?;
        let previous = self.hooks.defer_cancel.replace(true);
        let _guard =
            std::mem::DropGuard::new(self.hooks.clone(), |hooks| hooks.defer_cancel.set(previous));
        transaction(self)
    }

    pub fn take_notifications(&mut self) -> Vec<Notification> {
        self.hooks.notifications.take()
    }

    pub fn status(
        &mut self,
        root: &Path,
        depth: Depth,
        all: bool,
        remote: bool,
        ignored: bool,
    ) -> Result<Vec<Entry>> {
        self.collect_status(root, depth, all, remote, ignored, None)
            .map(|(entries, _)| entries)
    }

    pub fn preview_children(
        &mut self,
        root: &Path,
        remaining: usize,
        deadline: Instant,
    ) -> Result<(Vec<Entry>, bool)> {
        let previous = self.hooks.deadline.replace(Some(deadline));
        let _guard =
            std::mem::DropGuard::new(self.hooks.clone(), |hooks| hooks.deadline.set(previous));
        self.collect_status(
            root,
            Depth::Children,
            true,
            false,
            false,
            Some((remaining.saturating_add(1), deadline)),
        )
    }

    fn collect_status(
        &mut self,
        root: &Path,
        depth: Depth,
        all: bool,
        remote: bool,
        ignored: bool,
        limit: Option<(usize, Instant)>,
    ) -> Result<(Vec<Entry>, bool)> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let path = runtime.path(root, pool.raw)?;
        let mut batch = StatusBatch {
            runtime,
            entries: Vec::new(),
            limit,
            truncated: false,
        };
        let mut revision = -1;
        let result = runtime.check(unsafe {
            (runtime.svn.svn_client_status6)(
                &mut revision,
                self.context,
                path,
                &Revision::Head.into(),
                depth as i32,
                all as i32,
                remote as i32,
                1,
                ignored as i32,
                1,
                0,
                null_mut(),
                status_receiver,
                (&raw mut batch).cast(),
                pool.raw,
            )
        });
        if let Err(error) = result {
            self.check_cancelled()?;
            if !batch.truncated && !limit.is_some_and(|(_, deadline)| Instant::now() >= deadline) {
                return Err(error);
            }
            batch.truncated = true;
        }
        for entry in &mut batch.entries {
            entry.remote_checked = remote;
            if limit.is_none() && entry.conflict.is_some() {
                entry.conflict = Some(self.conflict_kind(&entry.path)?);
            }
            // Status exposes the copied flag but not the origin. A directory
            // can be replaced by another copy without changing its status.
            if limit.is_none()
                && entry.copied
                && entry.state == State::Added
                && entry.partner().is_none()
                && entry.conflict.is_none()
                && !entry.external
                && !entry.switched
            {
                let path = entry.path.to_str().context("Non-UTF-8 SVN copy path")?;
                entry.copy_from = self.info(path, Revision::Unspecified)?.copy_from;
            }
        }
        Ok((batch.entries, batch.truncated))
    }

    pub fn info(&mut self, target: &str, revision: Revision) -> Result<Info> {
        self.info_at(target, revision, revision)
    }

    pub fn info_at(&mut self, target: &str, peg: Revision, revision: Revision) -> Result<Info> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let path = runtime.target(target, pool.raw)?;
        let peg = Rev::from(peg);
        let revision = Rev::from(revision);
        let mut info: Option<Info> = None;
        runtime.check(unsafe {
            (runtime.svn.svn_client_info4)(
                path,
                &peg,
                &revision,
                0,
                0,
                0,
                0,
                null_mut(),
                info_receiver,
                (&raw mut info).cast(),
                self.context,
                pool.raw,
            )
        })?;
        info.context("No SVN information for this item")
    }

    pub fn replaces_file(&mut self, path: &Path) -> Result<bool> {
        // A plain replacement hides BASE from cat. With ancestry enabled, the
        // summary includes the kind of the deleted item before the addition.
        unsafe extern "C" fn summary(
            diff: *const ffi::DiffSummary,
            baton: Pointer,
            _: Pointer,
        ) -> Error {
            const DELETED: i32 = 3;
            const FILE: i32 = 1;
            let diff = unsafe { &*diff };
            if diff.change == DELETED
                && diff.kind == FILE
                && !diff.path.is_null()
                && unsafe { *diff.path } == 0
            {
                unsafe { *baton.cast::<bool>() = true };
            }
            null_mut()
        }
        let runtime = self.runtime;
        let pool = runtime.pool();
        let path = runtime.path(path, pool.raw)?;
        let mut file = false;
        runtime.check(unsafe {
            (runtime.svn.svn_client_diff_summarize2)(
                path,
                &Rev::from(Revision::Base),
                path,
                &Rev::from(Revision::Working),
                0,
                0,
                null_mut(),
                summary,
                (&raw mut file).cast(),
                self.context,
                pool.raw,
            )
        })?;
        Ok(file)
    }

    pub fn cat(&mut self, target: &str, revision: Revision, limit: usize) -> Result<Vec<u8>> {
        let mut contents = Vec::new();
        let mut too_large = false;
        let result = self.cat_chunks(target, revision, |chunk| {
            if chunk.len() > limit.saturating_sub(contents.len()) {
                too_large = true;
                return false;
            }
            contents.extend_from_slice(chunk);
            true
        });
        ensure!(!too_large, FileTooLarge);
        result?;
        Ok(contents)
    }

    pub fn cat_chunks(
        &mut self,
        target: &str,
        revision: Revision,
        mut consume: impl FnMut(&[u8]) -> bool,
    ) -> Result<()> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let path = runtime.target(target, pool.raw)?;
        let revision = Rev::from(revision);
        let mut output = Output {
            runtime,
            consume: &mut consume,
        };
        unsafe {
            let stream = (runtime.svn.svn_stream_create)((&raw mut output).cast(), pool.raw);
            (runtime.svn.svn_stream_set_write)(stream, write_bytes);
            runtime.check((runtime.svn.svn_client_cat3)(
                null_mut(),
                stream,
                path,
                &revision,
                &revision,
                1,
                self.context,
                pool.raw,
                pool.raw,
            ))?;
        }
        Ok(())
    }

    pub fn properties(&mut self, target: &str, revision: Revision) -> Result<Properties> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let path = runtime.target(target, pool.raw)?;
        let revision = Rev::from(revision);
        let mut receiver = Receiver {
            runtime,
            result: Properties::new(),
        };
        runtime.check(unsafe {
            (runtime.svn.svn_client_proplist4)(
                path,
                &revision,
                &revision,
                0,
                null_mut(),
                0,
                property_receiver,
                (&raw mut receiver).cast(),
                self.context,
                pool.raw,
            )
        })?;
        Ok(receiver.result)
    }

    pub fn set_property(&mut self, path: &Path, key: &str, value: Option<&[u8]>) -> Result<()> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let paths = runtime.array([runtime.path(path, pool.raw)?], pool.raw);
        let key = CString::new(key)?;
        // svn_string_t uses an explicit length but also promises a trailing NUL.
        let mut buffer = value.unwrap_or_default().to_vec();
        buffer.push(0);
        let data = ffi::StringData {
            data: buffer.as_ptr().cast(),
            len: buffer.len() - 1,
        };
        runtime.check(unsafe {
            (runtime.svn.svn_client_propset_local)(
                key.as_ptr(),
                if value.is_some() { &data } else { null() },
                paths,
                0,
                0,
                null_mut(),
                self.context,
                pool.raw,
            )
        })
    }

    pub fn log(&mut self, target: &str, start: Revision, limit: i32) -> Result<Vec<LogEntry>> {
        ensure!(limit > 0, "Invalid log limit");
        let runtime = self.runtime;
        let pool = runtime.pool();
        let paths = runtime.array([runtime.target(target, pool.raw)?], pool.raw);
        let range = ffi::RevisionRange {
            start: start.into(),
            end: Revision::Number(0).into(),
        };
        let ranges = runtime.array([&raw const range], pool.raw);
        let mut receiver = Receiver {
            runtime,
            result: Vec::<LogEntry>::new(),
        };
        runtime.check(unsafe {
            (runtime.svn.svn_client_log5)(
                paths,
                &Revision::Unspecified.into(),
                ranges,
                limit,
                1,
                0,
                0,
                null_mut(),
                log_receiver,
                (&raw mut receiver).cast(),
                self.context,
                pool.raw,
            )
        })?;
        Ok(receiver.result)
    }

    pub fn blame(&mut self, target: &str, end: Revision) -> Result<Vec<Annotation>> {
        self.blame_with_limit(target, end, 64 * 1024 * 1024)
    }

    pub(crate) fn blame_with_limit(
        &mut self,
        target: &str,
        end: Revision,
        limit: usize,
    ) -> Result<Vec<Annotation>> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let path = runtime.target(target, pool.raw)?;
        let mut receiver = Receiver {
            runtime,
            result: Annotations {
                lines: Vec::new(),
                remaining: limit,
            },
        };
        runtime.check(unsafe {
            let options = (runtime.svn.svn_diff_file_options_create)(pool.raw);
            (runtime.svn.svn_client_blame6)(
                null_mut(),
                null_mut(),
                path,
                &end.into(),
                &Revision::Number(1).into(),
                &end.into(),
                options,
                0,
                0,
                blame_receiver,
                (&raw mut receiver).cast(),
                self.context,
                pool.raw,
            )
        })?;
        Ok(receiver.result.lines)
    }

    pub fn add(&mut self, path: &Path, depth: Depth) -> Result<()> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let path = runtime.path(path, pool.raw)?;
        runtime.check(unsafe {
            (runtime.svn.svn_client_add5)(path, depth as i32, 0, 0, 0, 1, self.context, pool.raw)
        })
    }

    pub fn delete(&mut self, paths: &[PathBuf], force: bool, keep: bool) -> Result<()> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let paths = runtime.paths(paths, pool.raw)?;
        runtime.check(unsafe {
            (runtime.svn.svn_client_delete4)(
                paths,
                force as i32,
                keep as i32,
                null_mut(),
                None,
                null_mut(),
                self.context,
                pool.raw,
            )
        })
    }

    pub fn rename(&mut self, source: &Path, destination: &Path, metadata_only: bool) -> Result<()> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let sources = runtime.array([runtime.path(source, pool.raw)?], pool.raw);
        let destination = runtime.path(destination, pool.raw)?;
        runtime.check(unsafe {
            (runtime.svn.svn_client_move7)(
                sources,
                destination,
                0,
                0,
                0,
                metadata_only as i32,
                null_mut(),
                None,
                null_mut(),
                self.context,
                pool.raw,
            )
        })
    }

    pub fn branch(
        &mut self,
        source: &str,
        revision: i32,
        destination: &str,
        message: &str,
    ) -> Result<CommitResult> {
        *self.hooks.message.borrow_mut() = Some(CString::new(message)?);
        self.copy(source, revision, CopyDestination::Repository(destination))
    }

    pub fn restore_copy(&mut self, source: &str, revision: i32, destination: &Path) -> Result<()> {
        self.copy(source, revision, CopyDestination::WorkingCopy(destination))?;
        self.check_notifications()
    }

    fn copy(
        &mut self,
        source: &str,
        revision: i32,
        destination: CopyDestination<'_>,
    ) -> Result<CommitResult> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let revision = Rev::from(Revision::Number(revision));
        let source = ffi::CopySource {
            path: runtime.url(source, pool.raw)?,
            revision: &revision,
            peg_revision: &revision,
        };
        let sources = runtime.array([&raw const source], pool.raw);
        let (destination, make_parents) = match destination {
            CopyDestination::Repository(url) => (runtime.url(url, pool.raw)?, 1),
            CopyDestination::WorkingCopy(path) => (runtime.path(path, pool.raw)?, 0),
        };
        let mut result = CommitResult::default();
        let outcome = runtime.check(unsafe {
            (runtime.svn.svn_client_copy7)(
                sources,
                destination,
                0,
                make_parents,
                1,
                0,
                0,
                null_mut(),
                null_mut(),
                Some(committed),
                (&raw mut result).cast(),
                self.context,
                pool.raw,
            )
        });
        if let Err(error) = outcome {
            ensure!(result.revision.is_some(), "{error:#}");
            result.warning = Some(format!("Committed, but follow-up failed. {error:#}"));
        }
        Ok(result)
    }

    pub fn commit(
        &mut self,
        paths: &[PathBuf],
        message: &str,
        keep_locks: bool,
    ) -> Result<CommitResult> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        *self.hooks.message.borrow_mut() = Some(CString::new(message)?);
        let paths = runtime.paths(paths, pool.raw)?;
        let mut result = CommitResult::default();
        let outcome = runtime.check(unsafe {
            (runtime.svn.svn_client_commit6)(
                paths,
                0,
                keep_locks as i32,
                0,
                1,
                0,
                0,
                null_mut(),
                null_mut(),
                committed,
                (&raw mut result).cast(),
                self.context,
                pool.raw,
            )
        });
        if let Err(error) = outcome {
            ensure!(result.revision.is_some(), "{error:#}");
            result.warning = Some(format!("Committed, but follow-up failed. {error:#}"));
        }
        Ok(result)
    }

    pub fn update(
        &mut self,
        path: &Path,
        revision: Revision,
        include_externals: bool,
    ) -> Result<i32> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let paths = runtime.array([runtime.path(path, pool.raw)?], pool.raw);
        let mut revisions = null();
        unsafe {
            runtime.check((runtime.svn.svn_client_update4)(
                &mut revisions,
                paths,
                &revision.into(),
                Depth::Existing as i32,
                0,
                !include_externals as i32,
                0,
                1,
                0,
                self.context,
                pool.raw,
            ))?;
            let revisions = revisions.as_ref().context("Missing update result")?;
            ensure!(
                revisions.count == 1 && !revisions.elements.is_null(),
                "Missing revision"
            );
            let revision = *revisions.elements.cast::<i32>();
            self.check_notifications()?;
            ensure!(revision >= 0, "Update was skipped");
            Ok(revision)
        }
    }

    pub fn checkout(
        &mut self,
        url: &str,
        path: &Path,
        revision: Revision,
        include_externals: bool,
    ) -> Result<i32> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let url = runtime.url(url, pool.raw)?;
        let path = runtime.path(path, pool.raw)?;
        let revision = Rev::from(revision);
        let mut result = -1;
        self.hooks.checkout_count.set(Some(0));
        let _guard =
            std::mem::DropGuard::new(self.hooks.clone(), |hooks| hooks.checkout_count.set(None));
        runtime.check(unsafe {
            (runtime.svn.svn_client_checkout3)(
                &mut result,
                url,
                path,
                &revision,
                &revision,
                Depth::Infinity as i32,
                !include_externals as i32,
                0,
                self.context,
                pool.raw,
            )
        })?;
        self.check_notifications()?;
        ensure!(result >= 0, "Checkout was skipped");
        Ok(result)
    }

    pub fn lock(&mut self, paths: &[PathBuf], comment: &str) -> Result<()> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let paths = runtime.paths(paths, pool.raw)?;
        let comment = CString::new(comment)?;
        runtime.check(unsafe {
            (runtime.svn.svn_client_lock)(paths, comment.as_ptr(), 0, self.context, pool.raw)
        })?;
        self.check_notifications()
    }

    pub fn unlock(&mut self, paths: &[PathBuf]) -> Result<()> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let paths = runtime.paths(paths, pool.raw)?;
        runtime
            .check(unsafe { (runtime.svn.svn_client_unlock)(paths, 0, self.context, pool.raw) })?;
        self.check_notifications()
    }

    pub fn break_locks(&mut self, urls: &[String]) -> Result<()> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let urls = urls
            .iter()
            .map(|url| runtime.url(url, pool.raw))
            .collect::<Result<Vec<_>>>()?;
        ensure!(!urls.is_empty(), "No locks selected");
        let urls = runtime.array(urls, pool.raw);
        runtime
            .check(unsafe { (runtime.svn.svn_client_unlock)(urls, 1, self.context, pool.raw) })?;
        self.check_notifications()
    }

    pub fn check_notifications(&self) -> Result<()> {
        let notifications = self.hooks.notifications.borrow();
        let failures = notifications
            .iter()
            .filter_map(|event| event.error.as_deref())
            .collect::<Vec<_>>();
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    }

    pub fn revert(&mut self, paths: &[PathBuf], depth: Depth, metadata_only: bool) -> Result<()> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let paths = runtime.paths(paths, pool.raw)?;
        runtime.check(unsafe {
            (runtime.svn.svn_client_revert4)(
                paths,
                depth as i32,
                null_mut(),
                0,
                metadata_only as i32,
                1,
                self.context,
                pool.raw,
            )
        })?;
        self.check_notifications()
    }

    fn conflict_kind(&self, target: &Path) -> Result<ConflictKind> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let path = runtime.path(target, pool.raw)?;
        let mut conflict = null_mut();
        let mut text = 0;
        let mut properties = null();
        let mut tree = 0;
        runtime.check(unsafe {
            (runtime.svn.svn_client_conflict_get)(
                &mut conflict,
                path,
                self.context,
                pool.raw,
                pool.raw,
            )
        })?;
        ensure!(
            !conflict.is_null(),
            "Missing conflict at {}",
            target.display()
        );
        runtime.check(unsafe {
            (runtime.svn.svn_client_conflict_get_conflicted)(
                &mut text,
                &mut properties,
                &mut tree,
                conflict,
                pool.raw,
                pool.raw,
            )
        })?;
        let properties = unsafe { properties.as_ref() }.is_some_and(|array| array.count > 0);
        Ok(match (text != 0, properties, tree != 0) {
            (true, false, false) => ConflictKind::Text,
            (false, true, false) => ConflictKind::Property,
            (false, false, true) => ConflictKind::Tree,
            (false, false, false) => ConflictKind::Unknown,
            _ => ConflictKind::Multiple,
        })
    }

    pub fn resolve(&mut self, target: &Path, choice: Resolution) -> Result<()> {
        ensure!(
            choice == Resolution::Working || self.conflict_kind(target)? == ConflictKind::Text,
            "Mine and Theirs require a text-only conflict. Refresh the working copy."
        );
        let runtime = self.runtime;
        let pool = runtime.pool();
        let path = runtime.path(target, pool.raw)?;
        runtime.check(unsafe {
            (runtime.svn.svn_client_resolve)(path, 0, choice as i32, self.context, pool.raw)
        })?;
        self.check_notifications()
    }

    pub fn cleanup(&mut self, path: &Path, options: &Cleanup) -> Result<()> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let path = runtime.path(path, pool.raw)?;
        runtime.check(unsafe {
            (runtime.svn.svn_client_cleanup2)(
                path,
                options.break_locks as i32,
                options.repair_timestamps as i32,
                options.clear_cache as i32,
                options.vacuum as i32,
                options.include_externals as i32,
                self.context,
                pool.raw,
            )
        })
    }

    pub fn merge(
        &mut self,
        source: &str,
        revision: i32,
        destination: &Path,
        preview: bool,
    ) -> Result<Vec<Notification>> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let url = runtime.url(source, pool.raw)?;
        let path = runtime.path(destination, pool.raw)?;
        self.hooks.notifications.borrow_mut().clear();
        runtime.check(unsafe {
            (runtime.svn.svn_client_merge_peg5)(
                url,
                null_mut(),
                &Revision::Number(revision).into(),
                path,
                Depth::Existing as i32,
                0,
                0,
                0,
                0,
                preview as i32,
                0,
                null_mut(),
                self.context,
                pool.raw,
            )
        })?;
        if preview
            || self
                .hooks
                .notifications
                .borrow()
                .iter()
                .any(|event| event.error.is_some() && !event.skipped())
        {
            self.check_notifications()?;
        }
        Ok(self.take_notifications())
    }

    pub fn changelist(&mut self, paths: &[PathBuf], name: Option<&str>) -> Result<()> {
        let runtime = self.runtime;
        let pool = runtime.pool();
        let paths = runtime.paths(paths, pool.raw)?;
        runtime.check(unsafe {
            if let Some(name) = name {
                let name = CString::new(name)?;
                (runtime.svn.svn_client_add_to_changelist)(
                    paths,
                    name.as_ptr(),
                    0,
                    null_mut(),
                    self.context,
                    pool.raw,
                )
            } else {
                (runtime.svn.svn_client_remove_from_changelists)(
                    paths,
                    0,
                    null_mut(),
                    self.context,
                    pool.raw,
                )
            }
        })
    }
}

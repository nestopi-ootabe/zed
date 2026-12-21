use anyhow::{Context as _, Result, ensure};
use libloading::os::windows::Library;
use std::{
    ffi::{c_char, c_void},
    path::Path,
};

use crate::Revision;

pub type Pointer = *mut c_void;
pub type Text = *const c_char;
pub type Error = *mut ErrorData;
pub type Cancel = unsafe extern "C" fn(Pointer) -> Error;
pub type CommitCallback = unsafe extern "C" fn(*const CommitInfo, Pointer, Pointer) -> Error;
pub type WriteCallback = unsafe extern "C" fn(Pointer, Text, *mut usize) -> Error;
pub type SummaryCallback = unsafe extern "C" fn(*const DiffSummary, Pointer, Pointer) -> Error;
pub type SimplePrompt =
    unsafe extern "C" fn(*mut *mut SimpleCredential, Pointer, Text, Text, i32, Pointer) -> Error;
pub type PlaintextPrompt = unsafe extern "C" fn(*mut i32, Text, Pointer, Pointer) -> Error;

#[repr(C)]
pub struct SimpleCredential {
    pub username: Text,
    pub password: Text,
    pub may_save: i32,
}

// Subversion 1.14/1.15 public ABI, Win64 (long and svn_revnum_t are 32 bits).
// Only read documented prefixes of structures allocated by Subversion. Never
// allocate a context or write an entire prefix back over a newer structure.
#[repr(C)]
pub struct DiffSummary {
    pub path: Text,
    pub change: i32,
    properties_changed: i32,
    pub kind: i32,
}

#[repr(C)]
pub struct Version {
    pub major: i32,
    pub minor: i32,
    pub patch: i32,
}

#[repr(C)]
pub struct ErrorData {
    pub code: i32,
    pub message: Text,
    pub child: Error,
}

#[repr(C)]
pub struct Context {
    pub auth: Pointer,
    legacy: [Pointer; 4],
    pub config: Pointer,
    pub cancel: Option<Cancel>,
    pub cancel_baton: Pointer,
    pub notify: Option<unsafe extern "C" fn(Pointer, *const Notify, Pointer)>,
    pub notify_baton: Pointer,
    log2: [Pointer; 2],
    pub progress: Option<unsafe extern "C" fn(i64, i64, Pointer, Pointer)>,
    pub progress_baton: Pointer,
    pub log: Option<unsafe extern "C" fn(*mut Text, *mut Text, Pointer, Pointer, Pointer) -> Error>,
    pub log_baton: Pointer,
}

#[repr(C)]
pub struct Notify {
    pub path: Text,
    pub action: i32,
    kind: i32,
    mime: Text,
    lock: Pointer,
    pub error: Error,
    pub content_state: i32,
    pub prop_state: i32,
}

#[repr(C)]
pub struct LockData {
    path: Text,
    pub token: Text,
    pub owner: Text,
    pub comment: Text,
    dav: i32,
    pub creation_date: i64,
}

#[repr(C)]
pub struct Status {
    pub kind: i32,
    pub local_abspath: Text,
    size: i64,
    pub versioned: i32,
    pub conflicted: i32,
    pub node_status: i32,
    pub text_status: i32,
    pub prop_status: i32,
    locked: i32,
    pub copied: i32,
    pub repos_root_url: Text,
    uuid: Text,
    pub repos_relpath: Text,
    pub revision: i32,
    changed: i32,
    date: i64,
    author: Text,
    pub switched: i32,
    pub external: i32,
    pub lock: *const LockData,
    pub changelist: Text,
    pub depth: i32,
    old_kind: i32,
    pub repos_node_status: i32,
    repos_text: i32,
    repos_props: i32,
    pub repos_lock: *const LockData,
    old_changed: i32,
    old_date: i64,
    old_author: Text,
    compatibility: Pointer,
    pub moved_from: Text,
    pub moved_to: Text,
}

#[repr(C)]
pub struct InfoData {
    pub url: Text,
    pub revision: i32,
    pub root: Text,
    pub uuid: Text,
    pub kind: i32,
    size: i64,
    pub last_changed: i32,
    last_date: i64,
    last_author: Text,
    lock: Pointer,
    pub working_copy: *const WorkingCopy,
}

#[repr(C)]
pub struct WorkingCopy {
    schedule: i32,
    pub copy_from_url: Text,
    pub copy_from_revision: i32,
    checksum: Pointer,
    changelist: Text,
    depth: i32,
    recorded_size: i64,
    recorded_time: i64,
    conflicts: Pointer,
    pub root: Text,
}

#[repr(C)]
pub struct StringData {
    pub data: Text,
    pub len: usize,
}

#[repr(C)]
pub struct Log {
    legacy: Pointer,
    pub revision: i32,
    pub revprops: Pointer,
    children: i32,
    pub paths: Pointer,
}

#[repr(C)]
pub struct ChangedPath {
    pub action: u8,
    pub copy_from: Text,
    pub copy_revision: i32,
    pub kind: i32,
}

#[repr(C)]
pub struct CommitInfo {
    pub revision: i32,
    date: Text,
    author: Text,
    pub warning: Text,
}

#[repr(C)]
pub struct Array {
    pool: Pointer,
    element_size: i32,
    pub count: i32,
    capacity: i32,
    pub elements: Pointer,
}

#[repr(C)]
pub struct InheritedProperties {
    path: Text,
    pub properties: Pointer,
}

#[repr(C)]
pub struct Rev {
    kind: i32,
    value: i64,
}

impl From<Revision> for Rev {
    fn from(revision: Revision) -> Self {
        let (kind, value) = match revision {
            Revision::Unspecified => (0, 0),
            Revision::Number(number) => (1, i64::from(number)),
            Revision::Base => (5, 0),
            Revision::Working => (6, 0),
            Revision::Head => (7, 0),
        };
        Self { kind, value }
    }
}

#[repr(C)]
pub struct RevisionRange {
    pub start: Rev,
    pub end: Rev,
}

#[repr(C)]
pub struct CopySource {
    pub path: Text,
    pub revision: *const Rev,
    pub peg_revision: *const Rev,
}

type StatusReceiver = unsafe extern "C" fn(Pointer, Text, *const Status, Pointer) -> Error;
type InfoReceiver = unsafe extern "C" fn(Pointer, Text, *const InfoData, Pointer) -> Error;
type PropertyReceiver = unsafe extern "C" fn(Pointer, Text, Pointer, Pointer, Pointer) -> Error;
type LogReceiver = unsafe extern "C" fn(Pointer, *const Log, Pointer) -> Error;
type ListReceiver =
    unsafe extern "C" fn(Pointer, Text, *const i32, Pointer, Text, Text, Text, Pointer) -> Error;
type BlameReceiver = unsafe extern "C" fn(
    Pointer,
    i64,
    i32,
    Pointer,
    i32,
    Pointer,
    Text,
    *const StringData,
    i32,
    Pointer,
) -> Error;
type Client = *mut Context;
type RevisionPtr = *const Rev;

macro_rules! exports {
    ($name:ident, $($symbol:ident($($arg:ty),*) $(-> $result:ty)?;)*) => {
        pub struct $name {
            $(pub $symbol: unsafe extern "C" fn($($arg),*) $(-> $result)?,)*
            _libraries: Vec<Library>,
        }

        impl $name {
            pub fn load(directory: &Path, files: &[&str]) -> Result<Self> {
                ensure!(directory.is_absolute(), "SVN library path must be absolute");
                // Do not search the workspace or PATH for native code.
                let libraries = files.iter().map(|file| {
                    let path = directory.join(file);
                    unsafe { Library::load_with_flags(&path, 0x100 | 0x800) }
                        .with_context(|| format!("Could not load {}. Install the Zed SVN runtime.", path.display()))
                }).collect::<Result<Vec<_>>>()?;
                Ok(unsafe {
                    Self {
                        $($symbol: libraries.iter().find_map(|library| library.get(concat!(stringify!($symbol), "\0").as_bytes()).ok().map(|symbol| *symbol))
                            .context(stringify!($symbol))?,)*
                        _libraries: libraries,
                    }
                })
            }
        }
    };
}

exports!(Apr,
    apr_initialize() -> i32;
    apr_terminate();
    apr_pool_destroy(Pointer);
    apr_hash_get(Pointer, Text, isize) -> Pointer;
    apr_hash_first(Pointer, Pointer) -> Pointer;
    apr_hash_next(Pointer) -> Pointer;
    apr_hash_this(Pointer, *mut Text, *mut isize, *mut Pointer);
    apr_array_make(Pointer, i32, i32) -> Pointer;
    apr_array_push(Pointer) -> Pointer;
    apr_pstrdup(Pointer, Text) -> Text;
    apr_palloc(Pointer, usize) -> Pointer;
);

exports!(Svn,
    svn_subr_version() -> *const Version;
    svn_pool_create_ex(Pointer, Pointer) -> Pointer;
    svn_dso_initialize2() -> Error;
    svn_ra_initialize(Pointer) -> Error;
    svn_utf_initialize2(i32, Pointer);
    svn_error_clear(Error);
    svn_error_create(i32, Error, Text) -> Error;
    svn_strerror(i32, *mut c_char, usize) -> Text;
    svn_config_get_config(*mut Pointer, Text, Pointer) -> Error;
    svn_config_get_user_config_path(*mut Text, Text, Text, Pointer) -> Error;
    svn_client_create_context2(*mut Client, Pointer, Pointer) -> Error;
    svn_cmdline_create_auth_baton2(*mut Pointer, i32, Text, Text, Text, i32, i32, i32, i32, i32, i32, Pointer, Cancel, Pointer, Pointer) -> Error;
    svn_auth_get_platform_specific_client_providers(*mut Pointer, Pointer, Pointer) -> Error;
    svn_auth_get_simple_provider2(*mut Pointer, Option<PlaintextPrompt>, Pointer, Pointer);
    svn_auth_get_username_provider(*mut Pointer, Pointer);
    svn_auth_get_ssl_server_trust_file_provider(*mut Pointer, Pointer);
    svn_auth_get_ssl_client_cert_file_provider(*mut Pointer, Pointer);
    svn_auth_get_ssl_client_cert_pw_file_provider2(*mut Pointer, Option<PlaintextPrompt>, Pointer, Pointer);
    svn_auth_get_simple_prompt_provider(*mut Pointer, SimplePrompt, Pointer, i32, Pointer);
    svn_auth_open(*mut Pointer, Pointer, Pointer);
    svn_auth_set_parameter(Pointer, Text, Pointer);
    svn_dirent_canonicalize_safe(*mut Text, *mut Text, Text, Pointer, Pointer) -> Error;
    svn_uri_canonicalize_safe(*mut Text, *mut Text, Text, Pointer, Pointer) -> Error;
    svn_stream_create(Pointer, Pointer) -> Pointer;
    svn_stream_set_write(Pointer, WriteCallback);
    svn_diff_file_options_create(Pointer) -> Pointer;
    svn_wc_get_default_ignores(*mut *const Array, Pointer, Pointer) -> Error;
    svn_wc_match_ignore_list(Text, Pointer, Pointer) -> i32;
    svn_client_list4(Text, RevisionPtr, RevisionPtr, Pointer, i32, u32, i32, i32, ListReceiver, Pointer, Client, Pointer) -> Error;
    svn_client_status6(*mut i32, Client, Text, RevisionPtr, i32, i32, i32, i32, i32, i32, i32, Pointer, StatusReceiver, Pointer, Pointer) -> Error;
    svn_client_info4(Text, RevisionPtr, RevisionPtr, i32, i32, i32, i32, Pointer, InfoReceiver, Pointer, Client, Pointer) -> Error;
    svn_client_cat3(*mut Pointer, Pointer, Text, RevisionPtr, RevisionPtr, i32, Client, Pointer, Pointer) -> Error;
    svn_client_diff_summarize2(Text, RevisionPtr, Text, RevisionPtr, i32, i32, Pointer, SummaryCallback, Pointer, Client, Pointer) -> Error;
    svn_client_proplist4(Text, RevisionPtr, RevisionPtr, i32, Pointer, i32, PropertyReceiver, Pointer, Client, Pointer) -> Error;
    svn_client_propset_local(Text, *const StringData, Pointer, i32, i32, Pointer, Client, Pointer) -> Error;
    svn_client_log5(Pointer, RevisionPtr, Pointer, i32, i32, i32, i32, Pointer, LogReceiver, Pointer, Client, Pointer) -> Error;
    svn_client_blame6(*mut i32, *mut i32, Text, RevisionPtr, RevisionPtr, RevisionPtr, Pointer, i32, i32, BlameReceiver, Pointer, Client, Pointer) -> Error;
    svn_client_add5(Text, i32, i32, i32, i32, i32, Client, Pointer) -> Error;
    svn_client_delete4(Pointer, i32, i32, Pointer, Option<CommitCallback>, Pointer, Client, Pointer) -> Error;
    svn_client_move7(Pointer, Text, i32, i32, i32, i32, Pointer, Option<CommitCallback>, Pointer, Client, Pointer) -> Error;
    svn_client_copy7(Pointer, Text, i32, i32, i32, i32, i32, Pointer, Pointer, Option<CommitCallback>, Pointer, Client, Pointer) -> Error;
    svn_client_commit6(Pointer, i32, i32, i32, i32, i32, i32, Pointer, Pointer, CommitCallback, Pointer, Client, Pointer) -> Error;
    svn_client_update4(*mut *const Array, Pointer, RevisionPtr, i32, i32, i32, i32, i32, i32, Client, Pointer) -> Error;
    svn_client_checkout3(*mut i32, Text, Text, RevisionPtr, RevisionPtr, i32, i32, i32, Client, Pointer) -> Error;
    svn_client_lock(Pointer, Text, i32, Client, Pointer) -> Error;
    svn_client_unlock(Pointer, i32, Client, Pointer) -> Error;
    svn_client_revert4(Pointer, i32, Pointer, i32, i32, i32, Client, Pointer) -> Error;
    svn_client_conflict_get(*mut Pointer, Text, Client, Pointer, Pointer) -> Error;
    svn_client_conflict_get_conflicted(*mut i32, *mut *const Array, *mut i32, Pointer, Pointer, Pointer) -> Error;
    svn_client_resolve(Text, i32, i32, Client, Pointer) -> Error;
    svn_client_cleanup2(Text, i32, i32, i32, i32, i32, Client, Pointer) -> Error;
    svn_client_merge_peg5(Text, Pointer, RevisionPtr, Text, i32, i32, i32, i32, i32, i32, i32, Pointer, Client, Pointer) -> Error;
    svn_client_add_to_changelist(Pointer, Text, i32, Pointer, Client, Pointer) -> Error;
    svn_client_remove_from_changelists(Pointer, i32, Pointer, Client, Pointer) -> Error;
);

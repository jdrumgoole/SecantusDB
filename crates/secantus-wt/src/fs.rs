//! WiredTiger on files that are not the operating system's.
//!
//! WiredTiger reaches its files through a table of functions
//! (`WT_FILE_SYSTEM`) that an application may replace. [`FileSystem`] and
//! [`File`] are that table as Rust traits;
//! [`Connection::open_on`](crate::Connection::open_on) opens a store on them.
//!
//! WiredTiger takes a file system only from an extension loaded early in
//! `wiredtiger_open`, and finds the extension's entry point,
//! [`secantus_wt_file_system`], by name in the running program. So an
//! executable that calls `open_on` on a Unix system has to export that name:
//! its build script says
//! `cargo:rustc-link-arg=-Wl,--export-dynamic-symbol=secantus_wt_file_system`
//! (macOS: `-Wl,-exported_symbol,_secantus_wt_file_system`).

use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::io;
use std::sync::Arc;

use crate::sys;

/// What WiredTiger opens a file for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// A table or an index.
    Data,
    /// The write-ahead log. A commit that waits, waits for this file's `sync`.
    Log,
    /// WiredTiger's own small files.
    Other,
}

/// The files of a store. Names are relative to its home, with `/` between
/// their parts.
///
/// Changes may be kept in memory until something asks for them to be durable,
/// but they must become durable in the order they were made: `sync` of any
/// file, and a `remove` or `rename` with `durable`, covers every change to
/// every file before it.
pub trait FileSystem: Send + Sync {
    /// The names directly in `directory` (empty: the home) starting with
    /// `prefix`, without the directory.
    fn list(&self, directory: &str, prefix: &str) -> io::Result<Vec<String>>;
    fn exists(&self, name: &str) -> io::Result<bool>;
    /// Open a file, making it if `create` is set and it is not there.
    fn open(&self, name: &str, kind: FileKind, create: bool) -> io::Result<Box<dyn File>>;
    fn remove(&self, name: &str, durable: bool) -> io::Result<()>;
    /// Rename, replacing a file that has the new name.
    fn rename(&self, from: &str, to: &str, durable: bool) -> io::Result<()>;
    fn size(&self, name: &str) -> io::Result<u64>;
    /// Whether so much log has been written since the last checkpoint that
    /// the store should take another now, rather than read all of it back
    /// after a crash. The store asks a few times a second.
    fn wants_checkpoint(&self) -> bool {
        false
    }
}

/// An open file.
pub trait File: Send + Sync {
    /// Fill `out` from `offset`; a range that ends past the file is an error.
    fn read_at(&self, offset: u64, out: &mut [u8]) -> io::Result<()>;
    fn write_at(&self, offset: u64, bytes: &[u8]) -> io::Result<()>;
    fn size(&self) -> io::Result<u64>;
    fn truncate(&self, size: u64) -> io::Result<()>;
    /// Make the file durable. `wait` false: only see that it becomes so.
    fn sync(&self, wait: bool) -> io::Result<()>;
}

/// A [`FileSystem`] to open a store on, as an option of that open.
#[derive(Clone)]
pub struct Files(pub Arc<dyn FileSystem>);

impl std::fmt::Debug for Files {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Files")
    }
}

/// `base` first, so WiredTiger's pointer to it is a pointer to this.
#[repr(C)]
struct System {
    base: sys::WT_FILE_SYSTEM,
    fs: Arc<dyn FileSystem>,
    home: String,
}

#[repr(C)]
struct Handle {
    base: sys::WT_FILE_HANDLE,
    /// `None` for a directory, which WiredTiger opens only to sync.
    file: Option<Box<dyn File>>,
}

thread_local! {
    /// What the `wiredtiger_open` running on this thread is to use. The entry
    /// point is called inside it, on the same thread.
    static OPENING: RefCell<Option<(Arc<dyn FileSystem>, String)>> = const { RefCell::new(None) };
}

/// The configuration that has `wiredtiger_open` call the entry point.
pub(crate) const EXTENSION: &str =
    "extensions=[local={entry=secantus_wt_file_system,early_load=true}]";

/// Have the `wiredtiger_open` `open` makes use `fs`.
pub(crate) fn opening<T>(fs: Arc<dyn FileSystem>, home: &str, open: impl FnOnce() -> T) -> T {
    OPENING.with(|o| *o.borrow_mut() = Some((fs, home.trim_end_matches('/').to_string())));
    let out = open();
    OPENING.with(|o| o.borrow_mut().take());
    out
}

/// The entry point WiredTiger calls while a connection opens. Not for calling.
///
/// # Safety
/// `connection` is the connection being opened, as WiredTiger passes it.
#[no_mangle]
pub unsafe extern "C" fn secantus_wt_file_system(
    connection: *mut sys::WT_CONNECTION,
    _config: *mut c_void,
) -> c_int {
    let Some((fs, home)) = OPENING.with(|o| o.borrow_mut().take()) else {
        return libc_einval();
    };
    let system = Box::new(System {
        base: sys::WT_FILE_SYSTEM {
            fs_directory_list: Some(directory_list),
            fs_directory_list_single: Some(directory_list_single),
            fs_directory_list_free: Some(directory_list_free),
            fs_exist: Some(exist),
            fs_open_file: Some(open_file),
            fs_remove: Some(remove),
            fs_rename: Some(rename),
            fs_size: Some(size),
            terminate: Some(terminate),
        },
        fs,
        home,
    });
    let Some(set) = (*connection).set_file_system else {
        return libc_einval();
    };
    let system = Box::into_raw(system);
    let code = set(connection, system.cast(), std::ptr::null());
    if code != 0 {
        drop(Box::from_raw(system));
    }
    code
}

const EIO: c_int = 5;

fn libc_einval() -> c_int {
    22
}

fn code(e: &io::Error) -> c_int {
    match (e.raw_os_error(), e.kind()) {
        (Some(n), _) => n,
        (None, io::ErrorKind::NotFound) => 2,
        (None, io::ErrorKind::AlreadyExists) => 17,
        _ => EIO,
    }
}

/// Run a callback's body: an error becomes its code, with its text on standard
/// error (WiredTiger's own message will hold only the number), and a panic
/// stops here, since it cannot cross C.
fn answer(what: &str, run: impl FnOnce() -> io::Result<()>) -> c_int {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => {
            if e.kind() != io::ErrorKind::NotFound {
                eprintln!("secantus-wt: {what}: {e}");
            }
            code(&e)
        }
        Err(_) => {
            eprintln!("secantus-wt: {what}: the file system panicked");
            EIO
        }
    }
}

unsafe fn text<'a>(p: *const c_char) -> io::Result<&'a str> {
    if p.is_null() {
        return Ok("");
    }
    CStr::from_ptr(p)
        .to_str()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a file name that is not UTF-8"))
}

impl System {
    /// `name` without the home WiredTiger put before it.
    fn relative<'a>(&self, name: &'a str) -> &'a str {
        let rest = name.strip_prefix(self.home.as_str()).unwrap_or(name);
        let rest = rest.trim_start_matches('/');
        rest.strip_prefix("./").unwrap_or(rest)
    }
}

unsafe fn system<'a>(p: *mut sys::WT_FILE_SYSTEM) -> &'a System {
    &*p.cast::<System>()
}

unsafe fn list_into(
    file_system: *mut sys::WT_FILE_SYSTEM,
    directory: *const c_char,
    prefix: *const c_char,
    list: *mut *mut *mut c_char,
    count: *mut u32,
    most: usize,
) -> c_int {
    *list = std::ptr::null_mut();
    *count = 0;
    answer("listing files", || {
        let s = system(file_system);
        let mut directory = s.relative(text(directory)?).trim_end_matches('/');
        if directory == "." {
            directory = "";
        }
        let mut names = Vec::new();
        for name in s.fs.list(directory, text(prefix)?)?.into_iter().take(most) {
            names.push(CString::new(name)?.into_raw());
        }
        if !names.is_empty() {
            *count = names.len() as u32;
            *list = Box::into_raw(names.into_boxed_slice()).cast();
        }
        Ok(())
    })
}

unsafe extern "C" fn directory_list(
    file_system: *mut sys::WT_FILE_SYSTEM,
    _session: *mut sys::WT_SESSION,
    directory: *const c_char,
    prefix: *const c_char,
    list: *mut *mut *mut c_char,
    count: *mut u32,
) -> c_int {
    list_into(file_system, directory, prefix, list, count, usize::MAX)
}

unsafe extern "C" fn directory_list_single(
    file_system: *mut sys::WT_FILE_SYSTEM,
    _session: *mut sys::WT_SESSION,
    directory: *const c_char,
    prefix: *const c_char,
    list: *mut *mut *mut c_char,
    count: *mut u32,
) -> c_int {
    list_into(file_system, directory, prefix, list, count, 1)
}

unsafe extern "C" fn directory_list_free(
    _file_system: *mut sys::WT_FILE_SYSTEM,
    _session: *mut sys::WT_SESSION,
    list: *mut *mut c_char,
    count: u32,
) -> c_int {
    if !list.is_null() {
        let names = Box::from_raw(std::ptr::slice_from_raw_parts_mut(list, count as usize));
        for name in names.iter() {
            drop(CString::from_raw(*name));
        }
    }
    0
}

unsafe extern "C" fn exist(
    file_system: *mut sys::WT_FILE_SYSTEM,
    _session: *mut sys::WT_SESSION,
    name: *const c_char,
    exists: *mut bool,
) -> c_int {
    answer("looking for a file", || {
        let s = system(file_system);
        *exists = s.fs.exists(s.relative(text(name)?))?;
        Ok(())
    })
}

unsafe extern "C" fn open_file(
    file_system: *mut sys::WT_FILE_SYSTEM,
    _session: *mut sys::WT_SESSION,
    name: *const c_char,
    file_type: sys::WT_FS_OPEN_FILE_TYPE,
    flags: u32,
    handle: *mut *mut sys::WT_FILE_HANDLE,
) -> c_int {
    *handle = std::ptr::null_mut();
    answer("opening a file", || {
        let s = system(file_system);
        let full = text(name)?;
        let relative = s.relative(full);
        let file = if file_type == sys::WT_FS_OPEN_FILE_TYPE_WT_FS_OPEN_FILE_TYPE_DIRECTORY {
            None
        } else {
            let create = flags & sys::WT_FS_OPEN_CREATE != 0;
            if create && flags & sys::WT_FS_OPEN_EXCLUSIVE != 0 && s.fs.exists(relative)? {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            let kind = match file_type {
                sys::WT_FS_OPEN_FILE_TYPE_WT_FS_OPEN_FILE_TYPE_LOG => FileKind::Log,
                sys::WT_FS_OPEN_FILE_TYPE_WT_FS_OPEN_FILE_TYPE_DATA
                | sys::WT_FS_OPEN_FILE_TYPE_WT_FS_OPEN_FILE_TYPE_CHECKPOINT => FileKind::Data,
                _ => FileKind::Other,
            };
            Some(s.fs.open(relative, kind, create)?)
        };
        let base = sys::WT_FILE_HANDLE {
            file_system,
            name: CString::new(full)?.into_raw(),
            close: Some(handle_close),
            fh_advise: None,
            fh_extend: None,
            fh_extend_nolock: None,
            fh_lock: Some(handle_lock),
            fh_map: None,
            fh_map_discard: None,
            fh_map_preload: None,
            fh_unmap: None,
            fh_read: Some(handle_read),
            fh_size: Some(handle_size),
            fh_sync: Some(handle_sync),
            fh_sync_nowait: Some(handle_sync_nowait),
            fh_truncate: Some(handle_truncate),
            fh_write: Some(handle_write),
        };
        *handle = Box::into_raw(Box::new(Handle { base, file })).cast();
        Ok(())
    })
}

unsafe extern "C" fn remove(
    file_system: *mut sys::WT_FILE_SYSTEM,
    _session: *mut sys::WT_SESSION,
    name: *const c_char,
    flags: u32,
) -> c_int {
    answer("removing a file", || {
        let s = system(file_system);
        s.fs.remove(s.relative(text(name)?), flags & sys::WT_FS_DURABLE != 0)
    })
}

unsafe extern "C" fn rename(
    file_system: *mut sys::WT_FILE_SYSTEM,
    _session: *mut sys::WT_SESSION,
    from: *const c_char,
    to: *const c_char,
    flags: u32,
) -> c_int {
    answer("renaming a file", || {
        let s = system(file_system);
        let (from, to) = (s.relative(text(from)?), s.relative(text(to)?));
        s.fs.rename(from, to, flags & sys::WT_FS_DURABLE != 0)
    })
}

unsafe extern "C" fn size(
    file_system: *mut sys::WT_FILE_SYSTEM,
    _session: *mut sys::WT_SESSION,
    name: *const c_char,
    out: *mut sys::wt_off_t,
) -> c_int {
    answer("sizing a file", || {
        let s = system(file_system);
        *out = s.fs.size(s.relative(text(name)?))? as sys::wt_off_t;
        Ok(())
    })
}

unsafe extern "C" fn terminate(
    file_system: *mut sys::WT_FILE_SYSTEM,
    _session: *mut sys::WT_SESSION,
) -> c_int {
    drop(Box::from_raw(file_system.cast::<System>()));
    0
}

unsafe fn file<'a>(handle: *mut sys::WT_FILE_HANDLE) -> io::Result<&'a dyn File> {
    (*handle.cast::<Handle>())
        .file
        .as_deref()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "a directory"))
}

unsafe extern "C" fn handle_close(
    handle: *mut sys::WT_FILE_HANDLE,
    _session: *mut sys::WT_SESSION,
) -> c_int {
    let handle = Box::from_raw(handle.cast::<Handle>());
    drop(CString::from_raw(handle.base.name));
    0
}

/// The lock file guards the store against a second process on this machine,
/// which is not what decides who may write a store like this one.
unsafe extern "C" fn handle_lock(
    _handle: *mut sys::WT_FILE_HANDLE,
    _session: *mut sys::WT_SESSION,
    _lock: bool,
) -> c_int {
    0
}

unsafe extern "C" fn handle_read(
    handle: *mut sys::WT_FILE_HANDLE,
    _session: *mut sys::WT_SESSION,
    offset: sys::wt_off_t,
    len: usize,
    out: *mut c_void,
) -> c_int {
    answer("reading a file", || {
        let out = std::slice::from_raw_parts_mut(out.cast::<u8>(), len);
        file(handle)?.read_at(offset as u64, out)
    })
}

unsafe extern "C" fn handle_write(
    handle: *mut sys::WT_FILE_HANDLE,
    _session: *mut sys::WT_SESSION,
    offset: sys::wt_off_t,
    len: usize,
    bytes: *const c_void,
) -> c_int {
    answer("writing a file", || {
        let bytes = std::slice::from_raw_parts(bytes.cast::<u8>(), len);
        file(handle)?.write_at(offset as u64, bytes)
    })
}

unsafe extern "C" fn handle_size(
    handle: *mut sys::WT_FILE_HANDLE,
    _session: *mut sys::WT_SESSION,
    out: *mut sys::wt_off_t,
) -> c_int {
    answer("sizing a file", || {
        *out = file(handle)?.size()? as sys::wt_off_t;
        Ok(())
    })
}

unsafe extern "C" fn handle_truncate(
    handle: *mut sys::WT_FILE_HANDLE,
    _session: *mut sys::WT_SESSION,
    size: sys::wt_off_t,
) -> c_int {
    answer("truncating a file", || file(handle)?.truncate(size as u64))
}

unsafe extern "C" fn handle_sync(
    handle: *mut sys::WT_FILE_HANDLE,
    _session: *mut sys::WT_SESSION,
) -> c_int {
    answer("syncing a file", || {
        match &(*handle.cast::<Handle>()).file {
            Some(file) => file.sync(true),
            None => Ok(()),
        }
    })
}

unsafe extern "C" fn handle_sync_nowait(
    handle: *mut sys::WT_FILE_HANDLE,
    _session: *mut sys::WT_SESSION,
) -> c_int {
    answer("syncing a file", || {
        match &(*handle.cast::<Handle>()).file {
            Some(file) => file.sync(false),
            None => Ok(()),
        }
    })
}

//! 逐層以不跟隨連結的方式開啟目錄；清除時持有目錄及檔案控制代碼。

use std::io;

pub(super) use native::{Directories, LogFile};

pub(super) fn safe_component(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

pub(super) fn untrusted() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "日誌路徑或檔案身分無法驗證",
    )
}

#[cfg(unix)]
mod native {
    use std::ffi::{CString, OsStr};
    use std::fs::{File, Metadata, OpenOptions};
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::path::Path;

    use agent_proc_platform_posix::group_backend::log_file_identity;

    use super::untrusted;

    const DIRECTORY_FLAGS: libc::c_int = libc::O_DIRECTORY | libc::O_NOFOLLOW;
    const LOG_FLAGS: libc::c_int = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    const STICKY_BIT: u32 = 0o1000;

    pub(crate) struct Directories(File);

    impl Directories {
        pub(crate) fn open(root: &Path, scope: Option<&str>) -> io::Result<Self> {
            let state = root.parent().ok_or_else(untrusted)?;
            let Self(mut dir) = Self::open_path(root, state)?;
            if let Some(scope) = scope {
                dir = open_at(&dir, OsStr::new(scope), DIRECTORY_FLAGS)?;
                check_directory(&dir, true)?;
            }
            Ok(Self(dir))
        }

        pub(crate) fn open_state(state: &Path) -> io::Result<Self> {
            Self::open_path(state, state)
        }

        fn open_path(path: &Path, private_from: &Path) -> io::Result<Self> {
            if !super::super::normal_path(path) || path.file_name().is_none() {
                return Err(untrusted());
            }
            let mut dir = OpenOptions::new()
                .read(true)
                .custom_flags(DIRECTORY_FLAGS)
                .open("/")?;
            let mut ancestors = path
                .ancestors()
                .filter(|path| path.file_name().is_some())
                .collect::<Vec<_>>();
            while let Some(path) = ancestors.pop() {
                let name = path.file_name().ok_or_else(untrusted)?;
                dir = open_at(&dir, name, DIRECTORY_FLAGS)?;
                check_directory(&dir, path.starts_with(private_from))?;
            }
            Ok(Self(dir))
        }

        pub(crate) fn create_child(&self, name: &OsStr) -> io::Result<()> {
            let name = name_c_string(name)?;
            // SAFETY: 目錄控制代碼與單一子目錄名稱均有效。
            if unsafe { libc::mkdirat(self.0.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub(crate) fn open_log(self, name: &OsStr, exclusive: bool) -> io::Result<LogFile> {
            let file = open_regular_at(&self.0, name)?;
            validate_log(&file.metadata()?)?;
            if exclusive {
                // POSIX backend 將同一把鎖隨 stdout、stderr 交給服務，包含脫離群組的寫入者。
                file.try_lock().map_err(io::Error::from)?;
            }
            Ok(LogFile {
                directory: self.0,
                file,
                name: name.to_owned(),
            })
        }
    }

    fn name_c_string(name: &OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes()).map_err(|_| untrusted())
    }

    fn open_at(dir: &File, name: &OsStr, flags: libc::c_int) -> io::Result<File> {
        let name = name_c_string(name)?;
        // SAFETY: 目錄控制代碼與 NUL 結尾的名稱在呼叫期間有效。
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | flags,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat 成功後回傳新開啟的檔案描述元。
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn open_regular_at(dir: &File, name: &OsStr) -> io::Result<File> {
        let encoded = name_c_string(name)?;
        let mut stat = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: 目錄控制代碼、名稱與輸出緩衝區有效；成功時初始化 stat。
        if unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                encoded.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if unsafe { stat.assume_init() }.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(untrusted());
        }
        open_at(dir, name, LOG_FLAGS)
    }

    fn check_directory(dir: &File, private: bool) -> io::Result<()> {
        let metadata = dir.metadata()?;
        // SAFETY: geteuid 不接收指標，也不修改程序狀態。
        let uid = unsafe { libc::geteuid() };
        let mode = metadata.mode();
        let trusted = if private {
            metadata.uid() == uid && mode & 0o022 == 0
        } else {
            (metadata.uid() == 0 || metadata.uid() == uid)
                && (mode & 0o022 == 0 || mode & STICKY_BIT != 0)
        };
        if !trusted {
            return Err(untrusted());
        }
        Ok(())
    }

    fn validate_log(metadata: &Metadata) -> io::Result<()> {
        // SAFETY: geteuid 不接收指標，也不修改程序狀態。
        let uid = unsafe { libc::geteuid() };
        if !metadata.is_file()
            || metadata.uid() != uid
            || metadata.mode() & 0o077 != 0
            || metadata.nlink() != 1
        {
            return Err(untrusted());
        }
        Ok(())
    }

    pub(crate) struct LogFile {
        directory: File,
        file: File,
        name: std::ffi::OsString,
    }

    impl LogFile {
        pub(crate) fn metadata(&self) -> io::Result<Metadata> {
            self.file.metadata()
        }

        pub(crate) fn identity(&self) -> io::Result<String> {
            identity(&self.file)
        }

        pub(crate) fn remove(self) -> io::Result<()> {
            // 在私有目錄內最後一次確認名稱仍指向鎖住的檔案；unlinkat 不追蹤最後一層連結。
            let current = open_regular_at(&self.directory, &self.name)?;
            if identity(&current)? != self.identity()? {
                return Err(untrusted());
            }
            let name = name_c_string(&self.name)?;
            // SAFETY: 目錄控制代碼與單一檔名有效，並保留檔案鎖直到 unlinkat 完成。
            if unsafe { libc::unlinkat(self.directory.as_raw_fd(), name.as_ptr(), 0) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    fn identity(file: &File) -> io::Result<String> {
        validate_log(&file.metadata()?)?;
        log_file_identity(file)
    }
}

#[cfg(windows)]
mod native {
    use std::ffi::OsStr;
    use std::fs::{File, Metadata, OpenOptions};
    use std::io;
    use std::mem::size_of;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};

    use agent_proc_platform_windows::job_backend::log_file_identity;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FileDispositionInfo, SetFileInformationByHandle,
    };

    use super::untrusted;

    pub(crate) struct Directories {
        handles: Vec<File>,
        directory: PathBuf,
    }

    impl Directories {
        pub(crate) fn open_state(state: &Path) -> io::Result<Self> {
            if state.file_name().is_none() {
                return Err(untrusted());
            }
            Self::open(state, None)
        }

        pub(crate) fn open(root: &Path, scope: Option<&str>) -> io::Result<Self> {
            if !super::super::normal_path(root) {
                return Err(untrusted());
            }
            let directory = scope.map_or_else(|| root.to_owned(), |scope| root.join(scope));
            let mut ancestors = directory
                .ancestors()
                .filter(|path| path.has_root())
                .collect::<Vec<_>>();
            let mut handles = Vec::new();
            while let Some(path) = ancestors.pop() {
                // 不分享 DELETE，防止祖先在驗證至刪除期間被移走或替換。
                let file = OpenOptions::new()
                    .access_mode(FILE_READ_ATTRIBUTES)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
                    .open(path)?;
                let metadata = file.metadata()?;
                if !metadata.is_dir()
                    || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                {
                    return Err(untrusted());
                }
                handles.push(file);
            }
            Ok(Self { handles, directory })
        }

        pub(crate) fn create_child(&self, name: &OsStr) -> io::Result<()> {
            std::fs::create_dir(self.directory.join(name))
        }

        pub(crate) fn open_log(self, name: &OsStr, exclusive: bool) -> io::Result<LogFile> {
            let (access, share) = if exclusive {
                // 拒絕與現有或新寫入者共用，包含仍持有繼承 handle 的後代。
                (FILE_READ_ATTRIBUTES | DELETE, FILE_SHARE_READ)
            } else {
                (
                    FILE_READ_ATTRIBUTES,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                )
            };
            let file = OpenOptions::new()
                .access_mode(access)
                .share_mode(share)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(self.directory.join(name))?;
            if !file.metadata()?.is_file() {
                return Err(untrusted());
            }
            let log = LogFile {
                _directories: self.handles,
                file,
            };
            log.identity()?;
            Ok(log)
        }
    }

    pub(crate) struct LogFile {
        _directories: Vec<File>,
        file: File,
    }

    impl LogFile {
        pub(crate) fn metadata(&self) -> io::Result<Metadata> {
            self.file.metadata()
        }

        pub(crate) fn identity(&self) -> io::Result<String> {
            log_file_identity(&self.file)
        }

        pub(crate) fn remove(self) -> io::Result<()> {
            self.identity()?;
            let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
            // SAFETY: 控制代碼具 DELETE 權限，結構及長度符合 FileDispositionInfo。
            let success = unsafe {
                SetFileInformationByHandle(
                    self.file.as_raw_handle(),
                    FileDispositionInfo,
                    (&raw const disposition).cast(),
                    size_of::<FILE_DISPOSITION_INFO>() as u32,
                )
            };
            if success == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }
}

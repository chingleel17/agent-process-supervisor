#![cfg(windows)]

use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_proc_core::traits::{ProcessBackend, SpawnRequest};
use agent_proc_core::types::{ExecutionDomain, ProcessStatus, ProjectId, ServiceKey};
use agent_proc_platform_windows::job_backend::WindowsJobBackend;
use agent_proc_platform_windows::system::boot_id;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;

fn log_acl(path: &std::path::Path) -> String {
    let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut descriptor = std::ptr::null_mut();
    assert_eq!(
        unsafe {
            GetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut descriptor,
            )
        },
        0
    );
    let mut text = std::ptr::null_mut();
    let mut length = 0;
    assert_ne!(
        unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                &mut length,
            )
        },
        0
    );
    let result =
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length as usize) });
    unsafe {
        LocalFree(text.cast());
        LocalFree(descriptor);
    }
    result
}

static NEXT_CASE: AtomicU64 = AtomicU64::new(0);

#[test]
fn boot_identifier_is_stable_across_time_and_processes() {
    let first = boot_id().unwrap();
    assert!(!first.is_empty());
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(boot_id().unwrap(), first);
    let child = Command::new(env!("CARGO_BIN_EXE_shared-holder"))
        .arg("--boot-id")
        .output()
        .unwrap();
    assert!(child.status.success(), "子程序無法讀取開機識別");
    assert_eq!(String::from_utf8(child.stdout).unwrap().trim(), first);
}

#[test]
fn same_image_requires_holder_marker_when_reconnecting() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "agent-proc-shared-{}-{unique}-{}",
        std::process::id(),
        NEXT_CASE.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&dir).unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_shared-holder"));
    let backend = || {
        WindowsJobBackend::with_holder_args(
            exe.clone(),
            vec!["__job-holder".into()],
            Duration::from_millis(30),
        )
    };
    let request = SpawnRequest {
        service_key: ServiceKey {
            project: ProjectId(dir.to_string_lossy().into_owned()),
            domain: ExecutionDomain("local".into()),
            service_name: "service".into(),
        },
        argv: vec![exe.to_string_lossy().into_owned(), "--service".into()],
        cwd: dir.to_string_lossy().into_owned(),
        log_path: dir.join("service.log").to_string_lossy().into_owned(),
    };
    let spawned = backend().spawn(&request).unwrap();
    struct Owned<'a> {
        backend: &'a WindowsJobBackend,
        spawned: agent_proc_core::traits::SpawnedProcess,
    }
    impl Drop for Owned<'_> {
        fn drop(&mut self) {
            let _ = self
                .backend
                .terminate(&self.spawned.boundary, &self.spawned.identity);
        }
    }
    let reconnect = backend();
    let owned = Owned {
        backend: &reconnect,
        spawned,
    };
    let acl = log_acl(&dir.join("service.log"));
    assert!(acl.starts_with("D:P"), "日誌 DACL 未受保護：{acl}");
    assert_eq!(
        acl.matches('(').count(),
        2,
        "日誌只應允許使用者與系統：{acl}"
    );
    let inspected = reconnect
        .inspect_boundary(&owned.spawned.boundary, &owned.spawned.identity)
        .unwrap();
    assert!(inspected.stoppable);
    assert_eq!(inspected.status, ProcessStatus::Running);
    assert!(inspected.members.len() >= 2);
    let wrong_marker =
        WindowsJobBackend::with_holder_args(exe, vec!["__not-a-holder".into()], Duration::ZERO);
    let wrong = wrong_marker
        .inspect_boundary(&owned.spawned.boundary, &owned.spawned.identity)
        .unwrap();
    assert!(!wrong.stoppable);
    assert_eq!(wrong.status, ProcessStatus::Running);
    reconnect
        .terminate(&owned.spawned.boundary, &owned.spawned.identity)
        .unwrap();
}

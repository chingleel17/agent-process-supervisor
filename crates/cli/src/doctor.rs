use super::*;
use agent_proc_core::types::{BoundaryQuality, OwnerStatus, SurfaceStatus};

pub(super) fn run(json_output: bool) -> Result<i32, CliError> {
    let endpoint = Endpoint::for_user()?;
    let daemon = query_status(&endpoint)?;
    let status = status_document(&endpoint, daemon);
    // 不經過按需啟動路徑。開啟 registry 可能執行 migration 或使舊記錄失效，
    // 因此 daemon 不在線時也不直接開啟資料庫。
    let scopes = if daemon.is_some() {
        match ipc::call(
            &endpoint,
            ipc::PROTOCOL_VERSION,
            Request::List(ListRequest {
                project: None,
                refresh: false,
            }),
        )? {
            Response::List { scopes } => Some(scopes),
            other => return unexpected_reply(other),
        }
    } else {
        None
    };
    let platform_note = match std::env::consts::OS {
        "windows" => "Windows Job；無法脫離外層 Job 時，服務的保留能力無法保證。",
        "linux" => {
            "Linux 有 cgroup v2 委派時使用 cgroup，否則使用 process group；後者無法保留自行 setsid 的後代。logind 登出策略可能終止服務。"
        }
        "macos" => {
            "macOS process group；後代可能脫離，程序 cwd、argv 或 listener PID 可能因權限不足而無法驗證。"
        }
        _ => "此平台的程序邊界未驗證。",
    };
    let mut findings = Vec::new();
    for scope in scopes.iter().flatten() {
        if matches!(
            scope.process_status,
            ProcessStatus::Stopped | ProcessStatus::Failed
        ) {
            continue;
        }
        let suspicious = scope.ownership == Ownership::Suspected
            || matches!(
                scope.owner_status,
                OwnerStatus::Ended | OwnerStatus::Unreachable
            )
            || matches!(
                scope.process_status,
                ProcessStatus::Unknown | ProcessStatus::ReleasedUnverified
            )
            || scope.surface_status == SurfaceStatus::Unreachable;
        let degraded = matches!(scope.ownership, Ownership::Managed | Ownership::Descendant)
            && (!scope.boundary_verified || scope.boundary_quality != BoundaryQuality::Verified);
        let mut hints = Vec::new();
        if suspicious {
            hints.push("核對服務的來源與最後驗證時間，再以 inspect --refresh 查詢身分。");
        }
        if degraded {
            hints.push("邊界或保留能力未完整驗證，請核對程序樹與 boundary。");
        }
        if scope.log_size_warning.is_some() {
            hints.push("日誌超過容量提示門檻，請檢查服務的輸出量。");
        }
        if !hints.is_empty() {
            findings.push(json!({
                "scope_id": scope.scope_id, "service_key": scope.service_key,
                "host_surface": scope.host_surface, "ownership": scope.ownership,
                "started_by_session_id": scope.started_by_session_id, "process_status": scope.process_status,
                "surface_status": scope.surface_status, "owner_status": scope.owner_status,
                "boundary_quality": scope.boundary_quality, "boundary_reference": scope.boundary_reference,
                "boundary_verified": scope.boundary_verified, "suspected_residue": suspicious,
                "last_verified": scope.last_verified, "log_size_warning": scope.log_size_warning,
                "hints": hints
            }));
        }
    }
    let registry_status = if scopes.is_some() {
        "available"
    } else {
        "daemon_offline"
    };
    #[cfg(target_os = "linux")]
    let logind = {
        use agent_proc_platform_posix::group_backend::{kill_user_processes, user_linger};
        let kill = kill_user_processes();
        let warning = (kill != Some(false)).then_some("PERSISTENCE_UNVERIFIED");
        Some(json!({"kill_user_processes": kill, "linger": user_linger(), "warning": warning}))
    };
    #[cfg(not(target_os = "linux"))]
    let logind: Option<Value> = None;
    if json_output {
        println!(
            "{}",
            json!({"daemon": status, "registry": {"status": registry_status, "scope_count": scopes.as_ref().map(Vec::len)}, "platform": std::env::consts::OS, "platform_limit": platform_note, "logind": logind, "findings": findings})
        );
    } else {
        output(status, false);
        match scopes {
            Some(scopes) => println!(
                "Registry：{} 個 scope，{} 個需要檢查。",
                scopes.len(),
                findings.len()
            ),
            None => println!("Registry：daemon 未運行，未讀取。"),
        }
        println!("{platform_note}");
        if let Some(policy) = logind {
            println!("logind：{policy}");
        }
        for item in findings {
            println!(
                "{}（{}，{}） 最後驗證：{}",
                item["scope_id"], item["host_surface"], item["ownership"], item["last_verified"]
            );
            for hint in item["hints"].as_array().into_iter().flatten() {
                println!("  {}", hint.as_str().unwrap_or_default());
            }
            if let Some(bytes) = item["log_size_warning"]["size_bytes"].as_u64() {
                println!(
                    "  日誌 {bytes} bytes，提示門檻 {} bytes。",
                    item["log_size_warning"]["threshold_bytes"]
                );
            }
        }
    }
    Ok(0)
}

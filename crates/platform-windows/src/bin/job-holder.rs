//! Windows Job handle 持有程序；非 Windows 平台只保留空的進入點以通過建置。

#[cfg(windows)]
fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    // 測試專用的結束證明目錄；整合測試以相同路徑建立 backend。
    let markers = std::env::temp_dir().join("agent-proc-test-job-exits");
    if let Err(error) = agent_proc_platform_windows::job_backend::run_holder(&args, Some(&markers))
    {
        eprintln!("Job 持有程序啟動失敗：{error}");
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {}

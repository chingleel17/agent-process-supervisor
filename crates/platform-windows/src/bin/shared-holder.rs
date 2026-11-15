//! 測試用單一映像：同時作為 Job 持有程序與服務。

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "__job-holder") {
        if let Err(error) = agent_proc_platform_windows::job_backend::run_holder(&args[1..], None) {
            eprintln!("持有程序啟動失敗：{error}");
            std::process::exit(1);
        }
    } else if args.first().is_some_and(|arg| arg == "--service") {
        std::thread::sleep(std::time::Duration::from_secs(30));
    } else if args.first().is_some_and(|arg| arg == "--boot-id") {
        match agent_proc_platform_windows::system::boot_id() {
            Ok(id) => println!("{id}"),
            Err(error) => {
                eprintln!("讀取開機識別失敗：{error}");
                std::process::exit(1);
            }
        }
    } else {
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {}

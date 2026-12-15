//! 受限的 Windows 命令解析；批次引數沿用 Rust 1.99.0 的安全建構規則。

use std::env;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";
const ALLOWED_UNQUOTED: &str = r"#$*+-./:?@\_";
const PERCENT_ESCAPE_PREFIX: &str = "%%cd:~,";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Executable,
    Batch,
}

pub(crate) struct PreparedCommand {
    pub(crate) application: PathBuf,
    pub(crate) command_line: Vec<u16>,
}

/// Rust 1.99.0 的 resolve_exe 不用 PATHEXT：只補 .exe，並搜尋應用程式／系統目錄及父 PATH。
/// 本專案刻意只搜尋父程序 PATH 的絕對項目，不隱含搜尋 cwd／應用程式或系統目錄；
/// 裸名稱依 PATHEXT 順序搜尋 .com/.exe/.cmd/.bat。
/// Rust 1.99.0 的 Command.env("PATH") 另會優先使用子程序 PATH；目前 SpawnRequest
/// 沒有個別子程序環境覆寫，CreateProcessW 繼承 daemon 環境，故以 daemon 的 PATH 為準。
/// 依據：<https://github.com/rust-lang/rust/blob/b940084d7eb6a299eb4bfeb8e34901bc051e7ac4/library/std/src/sys/process/windows.rs#L180-L203>
/// 依據：<https://github.com/rust-lang/rust/blob/b940084d7eb6a299eb4bfeb8e34901bc051e7ac4/library/std/src/sys/process/windows.rs#L350-L477>
pub fn executable_path(program: &str) -> Option<PathBuf> {
    let (path, kind) = resolve(program).ok()?;
    (kind == Kind::Executable).then_some(path)
}

fn resolve(program: &str) -> io::Result<(PathBuf, Kind)> {
    resolve_with(
        program,
        env::var_os("PATH").as_deref(),
        env::var_os("PATHEXT").as_deref(),
        Path::is_file,
    )
}

fn resolve_with(
    program: &str,
    path: Option<&OsStr>,
    pathext: Option<&OsStr>,
    exists: impl Fn(&Path) -> bool,
) -> io::Result<(PathBuf, Kind)> {
    if program.is_empty() || program.contains('\0') || program.ends_with(['\\', '/']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "命令名稱為空或含無效字元",
        ));
    }
    let name = Path::new(program);
    let extensions = extensions(pathext);
    let names: Vec<PathBuf> = match name.extension().and_then(OsStr::to_str) {
        Some(ext) if kind(ext).is_some() => vec![name.to_path_buf()],
        Some(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "只支援 .exe/.com/.cmd/.bat 啟動檔",
            ));
        }
        None => extensions
            .iter()
            .map(|extension| {
                let mut value = name.as_os_str().to_os_string();
                value.push(extension);
                PathBuf::from(value)
            })
            .collect(),
    };
    let explicit = name.is_absolute() || program.contains(['\\', '/']);
    let directories: Vec<PathBuf> = if explicit {
        vec![PathBuf::new()]
    } else {
        path.into_iter()
            .flat_map(env::split_paths)
            .filter(|directory| directory.is_absolute())
            .collect()
    };
    for directory in directories {
        for candidate in &names {
            let candidate = directory.join(candidate);
            if exists(&candidate) {
                let suffix = candidate
                    .extension()
                    .and_then(OsStr::to_str)
                    .and_then(kind)
                    .expect("候選副檔名已限制");
                return Ok((candidate, suffix));
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("找不到啟動命令 {program}（已依 PATH/PATHEXT 查詢，不搜尋目前目錄）"),
    ))
}

fn extensions(pathext: Option<&OsStr>) -> Vec<String> {
    let value = pathext
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| OsStr::new(DEFAULT_PATHEXT));
    value
        .to_string_lossy()
        .split(';')
        .filter_map(|ext| {
            let ext = ext.trim();
            let suffix = ext.strip_prefix('.')?;
            kind(suffix).map(|_| format!(".{suffix}"))
        })
        .collect()
}

fn kind(extension: &str) -> Option<Kind> {
    if extension.eq_ignore_ascii_case("exe") || extension.eq_ignore_ascii_case("com") {
        Some(Kind::Executable)
    } else if extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat") {
        Some(Kind::Batch)
    } else {
        None
    }
}

pub(crate) fn prepare(program: &str, args: &[String]) -> io::Result<PreparedCommand> {
    let (resolved, kind) = resolve(program)?;
    let (application, command_line) = match kind {
        Kind::Executable => {
            // lpApplicationName 是解析後路徑；PEB 命令列 argv[0] 保持使用者原值。
            let text = std::iter::once(super::job_backend::quote(program))
                .chain(args.iter().map(|arg| super::job_backend::quote(arg)))
                .collect::<Vec<_>>()
                .join(" ");
            (resolved, text.encode_utf16().chain(Some(0)).collect())
        }
        Kind::Batch => (
            system_command_prompt()?,
            batch_command_line(&resolved, args)?,
        ),
    };
    Ok(PreparedCommand {
        application,
        command_line,
    })
}

/// 冷啟動時重建曾交給 CreateProcess 的批次命令列，只比對、不執行。
pub fn batch_root_matches(program: &str, args: &[String], observed: &[String]) -> bool {
    if !observed
        .first()
        .is_some_and(|word| word.eq_ignore_ascii_case("cmd.exe"))
    {
        return false;
    }
    let Ok((script, Kind::Batch)) = resolve(program) else {
        return false;
    };
    let Ok(command_line) = batch_command_line(&script, args) else {
        return false;
    };
    let Ok(text) = String::from_utf16(&command_line[..command_line.len() - 1]) else {
        return false;
    };
    matches!(crate::observer::parse_argv(&text), agent_proc_core::evidence::Evidence::Present(expected) if expected == observed)
}

/// 沿用 managed 的解析與批次引數規則，前景執行並等待原始退出狀態。
pub fn run_foreground(program: &str, args: &[String]) -> io::Result<ExitStatus> {
    let (resolved, kind) = resolve(program)?;
    match kind {
        Kind::Executable => Command::new(resolved).args(args).status(),
        Kind::Batch => {
            let escaped = OsString::from_wide(&batch_arguments(&resolved, args)?);
            Command::new(system_command_prompt()?)
                .raw_arg(escaped)
                .status()
        }
    }
}

/// 依 Rust 1.99.0 make_bat_command_line/append_bat_arg：cmd.exe /e:ON /v:OFF /d /c，
/// Regular 引數的 CR/LF/NUL 拒絕、百分號替換、cmd 特殊字元引號處理。
/// 依據：https://github.com/rust-lang/rust/blob/b940084d7eb6a299eb4bfeb8e34901bc051e7ac4/library/std/src/sys/args/windows.rs#L215-L343
pub(crate) fn batch_command_line(script: &Path, args: &[String]) -> io::Result<Vec<u16>> {
    let mut command: Vec<u16> = "cmd.exe ".encode_utf16().collect();
    command.extend(batch_arguments(script, args)?);
    command.push(0);
    Ok(command)
}

fn batch_arguments(script: &Path, args: &[String]) -> io::Result<Vec<u16>> {
    // cmd.exe 不能以 Windows verbatim 前綴執行批次檔；只對已解析的本機 drive/UNC 路徑移除此表示前綴。
    let script = cmd_script_path(script)?;
    let script: Vec<u16> = script.as_os_str().encode_wide().collect();
    if script.contains(&(b'"' as u16))
        || script.last() == Some(&(b'\\' as u16))
        || script.contains(&0)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "批次檔路徑含引號、NUL 或結尾反斜線，不能安全執行",
        ));
    }
    let mut command: Vec<u16> = "/e:ON /v:OFF /d /c \"\"".encode_utf16().collect();
    command.extend_from_slice(&script);
    command.push('"' as u16);
    for arg in args {
        if arg.contains(['\r', '\n', '\0']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "批次檔引數含換行或 NUL，無法安全跳脫",
            ));
        }
        command.push(' ' as u16);
        append_batch_arg(&mut command, arg);
    }
    command.push('"' as u16);
    Ok(command)
}

fn cmd_script_path(path: &Path) -> io::Result<PathBuf> {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return Ok(PathBuf::from(format!(r"\\{rest}")));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        if rest.as_bytes().get(1) != Some(&b':') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cmd.exe 無法使用此批次檔路徑",
            ));
        }
        return Ok(PathBuf::from(rest));
    }
    Ok(path.to_path_buf())
}

fn append_batch_arg(command: &mut Vec<u16>, arg: &str) {
    let quote = arg.is_empty()
        || arg.ends_with('\\')
        || arg.chars().any(|ch| {
            ch.is_control()
                || ch.is_ascii() && !(ch.is_ascii_alphanumeric() || ALLOWED_UNQUOTED.contains(ch))
        });
    if quote {
        command.push('"' as u16);
    }
    let mut slashes = 0;
    for unit in arg.encode_utf16() {
        if unit == b'\\' as u16 {
            slashes += 1;
        } else {
            if unit == b'"' as u16 {
                command.extend(std::iter::repeat_n(b'\\' as u16, slashes));
                command.push(b'"' as u16);
            } else if unit == b'%' as u16 {
                command.extend(PERCENT_ESCAPE_PREFIX.encode_utf16());
            }
            slashes = 0;
        }
        command.push(unit);
    }
    if quote {
        command.extend(std::iter::repeat_n(b'\\' as u16, slashes));
        command.push('"' as u16);
    }
}

fn system_command_prompt() -> io::Result<PathBuf> {
    let mut buffer = vec![0u16; 260];
    loop {
        let length =
            unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        if length >= buffer.len() {
            buffer.resize(length + 1, 0);
            continue;
        }
        buffer.truncate(length);
        return Ok(PathBuf::from(OsString::from_wide(&buffer)).join("cmd.exe"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_path_and_pathext_in_order_without_implicit_cwd() {
        let root = PathBuf::from(r"C:\test-path");
        let other = PathBuf::from(r"C:\other-path");
        let dirs = env::join_paths([&root, &other]).unwrap();
        let known = [
            root.join("tool.cmd"),
            root.join("tool.exe"),
            root.join("tool.com"),
            root.join("script.bat"),
            other.join("late.exe"),
        ];
        let exists = |path: &Path| {
            known.iter().any(|entry| {
                entry
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&path.to_string_lossy())
            })
        };
        let (found, kind) =
            resolve_with("tool", Some(&dirs), Some(OsStr::new(".CMD;.EXE")), exists).unwrap();
        assert!(
            found
                .to_string_lossy()
                .eq_ignore_ascii_case(&root.join("tool.cmd").to_string_lossy())
        );
        assert_eq!(kind, Kind::Batch);
        let (found, _) =
            resolve_with("tool", Some(&dirs), Some(OsStr::new(".EXE;.CMD")), exists).unwrap();
        assert!(
            found
                .to_string_lossy()
                .eq_ignore_ascii_case(&root.join("tool.exe").to_string_lossy())
        );
        assert_eq!(
            resolve_with("tool.exe", Some(&dirs), None, exists)
                .unwrap()
                .0,
            root.join("tool.exe")
        );
        assert_eq!(
            resolve_with("tool.com", Some(&dirs), None, exists)
                .unwrap()
                .1,
            Kind::Executable
        );
        assert_eq!(
            resolve_with("script.bat", Some(&dirs), None, exists)
                .unwrap()
                .1,
            Kind::Batch
        );
        assert!(
            resolve_with(
                &root.join("tool").to_string_lossy(),
                None,
                Some(OsStr::new(".CMD;.EXE")),
                exists
            )
            .unwrap()
            .0
            .to_string_lossy()
            .eq_ignore_ascii_case(&root.join("tool.cmd").to_string_lossy())
        );
        assert_eq!(
            resolve_with("tool", None, None, exists).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            resolve_with("tool", Some(OsStr::new(".;subdir")), None, exists)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert!(
            resolve_with("missing", Some(&dirs), None, exists)
                .unwrap_err()
                .to_string()
                .contains("missing")
        );
    }

    #[test]
    fn batch_quoting_matches_rust_199_regular_args_and_rejects_unsafe_input() {
        let path = Path::new(r"C:\test-path\run.cmd");
        let output = |args: &[&str]| {
            String::from_utf16_lossy(
                &batch_command_line(
                    path,
                    &args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>(),
                )
                .unwrap()[..],
            )
        };
        assert_eq!(
            output(&["a b"]),
            "cmd.exe /e:ON /v:OFF /d /c \"\"C:\\test-path\\run.cmd\" \"a b\"\"\0"
        );
        assert!(output(&["a\"b"]).contains("\"a\"\"b\""));
        assert!(
            output(&["%CD%", "^", "&", "|"]).contains("\"%%cd:~,%CD%%cd:~,%\" \"^\" \"&\" \"|\"")
        );
        assert!(output(&["C:\\tail\\"]).contains("\"C:\\tail\\\\\""));
        assert!(output(&[""]).contains(" \"\"\""));
        for bad in ["a\r", "a\n", "a\0"] {
            assert_eq!(
                batch_command_line(path, &[bad.into()]).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert!(batch_command_line(Path::new("bad\"name.cmd"), &[]).is_err());
        assert!(batch_command_line(Path::new("bad\\"), &[]).is_err());
        assert_eq!(
            cmd_script_path(Path::new(r"\\?\C:\test-path\run.cmd")).unwrap(),
            PathBuf::from(r"C:\test-path\run.cmd")
        );
    }
}

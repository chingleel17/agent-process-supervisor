//! 供服務比對使用的保守 argv 正規化與穩定 fingerprint。

/// 可移除 port 的命令樣式；新增樣式時須同時補上對應測試。
const KNOWN_PORT_COMMANDS: &[KnownPortCommand] = &[
    KnownPortCommand::new("vite", &[], PortStyle::Long),
    KnownPortCommand::new("next", &["dev"], PortStyle::LongAndShort),
    KnownPortCommand::new(
        "npm",
        &["run"],
        PortStyle::Script {
            require_separator: true,
        },
    ),
    KnownPortCommand::new(
        "pnpm",
        &["run"],
        PortStyle::Script {
            require_separator: false,
        },
    ),
    KnownPortCommand::new(
        "yarn",
        &["run"],
        PortStyle::Script {
            require_separator: false,
        },
    ),
    KnownPortCommand::new(
        "bun",
        &["run"],
        PortStyle::Script {
            require_separator: false,
        },
    ),
    KnownPortCommand::new(
        "python",
        &["-m", "http.server"],
        PortStyle::PythonPositional,
    ),
    KnownPortCommand::new(
        "python3",
        &["-m", "http.server"],
        PortStyle::PythonPositional,
    ),
    KnownPortCommand::new("php", &["artisan", "serve"], PortStyle::Long),
    KnownPortCommand::new("rails", &["server"], PortStyle::LongAndShort),
];

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const FINGERPRINT_VERSION: &[u8] = b"argv-fingerprint-v1\0";

#[derive(Clone, Copy)]
enum PortStyle {
    Long,
    LongAndShort,
    PythonPositional,
    Script { require_separator: bool },
}

struct KnownPortCommand {
    program: &'static str,
    prefix: &'static [&'static str],
    style: PortStyle,
}

impl KnownPortCommand {
    const fn new(program: &'static str, prefix: &'static [&'static str], style: PortStyle) -> Self {
        Self {
            program,
            prefix,
            style,
        }
    }

    fn matches(&self, command: &str, argv: &[String]) -> bool {
        let start = self.prefix.len() + 1;
        self.program == command
            && argv.get(1..start).is_some_and(|args| {
                args.iter()
                    .map(String::as_str)
                    .eq(self.prefix.iter().copied())
            })
            && (!matches!(self.style, PortStyle::Script { .. }) || argv.get(start).is_some())
    }
}

/// 產生比對用 argv，不修改啟動程序時使用的原始 argv。
/// `windows` 由呼叫端依執行域注入，不依編譯主機的作業系統推斷。
pub fn normalize_argv(argv: &[String], windows: bool) -> Vec<String> {
    let Some(program) = argv.first() else {
        return Vec::new();
    };
    let command = command_name(program, windows);
    let style = KNOWN_PORT_COMMANDS
        .iter()
        .find(|rule| rule.matches(&command, argv))
        .map(|rule| {
            let start =
                rule.prefix.len() + 1 + usize::from(matches!(rule.style, PortStyle::Script { .. }));
            (start, rule.style)
        });

    let mut result = Vec::with_capacity(argv.len());
    let mut index = 0;
    while index < argv.len() {
        if let Some((start, style)) = style
            && index >= start
        {
            if matches!(style, PortStyle::PythonPositional)
                && index == start
                && valid_port(&argv[index])
            {
                index += 1;
                continue;
            }
            let forwarded = match style {
                PortStyle::Script { require_separator } => {
                    !require_separator || argv[start..index].iter().any(|arg| arg == "--")
                }
                _ => true,
            };
            if forwarded && let Some(consumed) = port_flag_len(argv, index, style) {
                index += consumed;
                continue;
            }
            // 轉發分隔符在移除唯一的 port 旗標後沒有意義。
            if matches!(style, PortStyle::Script { .. })
                && argv[index] == "--"
                && port_flag_len(argv, index + 1, style) == Some(argv.len() - index - 1)
            {
                index = argv.len();
                continue;
            }
        }
        let token = &argv[index];
        if windows && is_windows_path(token) {
            let mut path = token.replace('\\', "/").to_ascii_lowercase();
            if index == 0
                && let Some(stripped) = path
                    .strip_suffix(".exe")
                    .or_else(|| path.strip_suffix(".cmd"))
            {
                path = stripped.to_owned();
            }
            result.push(path);
        } else {
            result.push(token.clone());
        }
        index += 1;
    }
    result
}

/// 以長度框定的 UTF-8 argv token 計算固定版本的 64-bit FNV-1a（小寫十六進位）。
/// 這是重現性識別碼，並非防碰撞或驗證程序身分的安全雜湊。
pub fn fingerprint_argv(argv: &[String], windows: bool) -> String {
    let normalized = normalize_argv(argv, windows);
    let mut hash = fnv_update(FNV_OFFSET_BASIS, FINGERPRINT_VERSION);
    for token in &normalized {
        hash = fnv_update(hash, &(token.len() as u64).to_le_bytes());
        hash = fnv_update(hash, token.as_bytes());
    }
    format!("{hash:016x}")
}

fn fnv_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME);
    }
    hash
}

fn command_name(program: &str, windows: bool) -> String {
    if windows && is_windows_path(program) {
        let basename = program.rsplit(['\\', '/']).next().unwrap_or(program);
        let basename = basename.to_ascii_lowercase();
        basename
            .strip_suffix(".exe")
            .or_else(|| basename.strip_suffix(".cmd"))
            .unwrap_or(&basename)
            .to_owned()
    } else {
        program.rsplit('/').next().unwrap_or(program).to_owned()
    }
}

fn is_windows_path(token: &str) -> bool {
    let bytes = token.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/'))
        || token.starts_with("\\\\")
        || token.starts_with("//")
        || token.starts_with(".\\")
        || token.starts_with("./")
        || token.starts_with("..\\")
        || token.starts_with("../")
}

fn valid_port(token: &str) -> bool {
    token.parse::<u16>().is_ok()
}

fn port_flag_len(argv: &[String], index: usize, style: PortStyle) -> Option<usize> {
    if matches!(style, PortStyle::PythonPositional) {
        return None;
    }
    let flag = argv.get(index)?.as_str();
    let short = matches!(style, PortStyle::LongAndShort);
    if flag == "--port" || (short && flag == "-p") {
        return argv
            .get(index + 1)
            .filter(|value| valid_port(value))
            .map(|_| 2);
    }
    if flag.strip_prefix("--port=").is_some_and(valid_port)
        || (short && flag.strip_prefix("-p=").is_some_and(valid_port))
    {
        return Some(1);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{FNV_OFFSET_BASIS, fingerprint_argv, fnv_update, normalize_argv};

    type NormalizationCase = (
        &'static str,
        bool,
        &'static [&'static str],
        &'static [&'static str],
        &'static [&'static str],
        bool,
    );

    fn args(input: &[&str]) -> Vec<String> {
        input.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn port_normalization_cases() {
        let cases: &[NormalizationCase] = &[
            (
                "vite --port",
                false,
                &["vite", "--port", "5174"],
                &["vite"],
                &["vite"],
                true,
            ),
            (
                "vite --port=",
                false,
                &["vite", "--port=5174"],
                &["vite"],
                &["vite"],
                true,
            ),
            (
                "next dev",
                false,
                &["next", "dev", "-p", "3001"],
                &["next", "dev"],
                &["next", "dev"],
                true,
            ),
            (
                "npm forwarded",
                false,
                &["npm", "run", "dev", "--", "--port", "5174"],
                &["npm", "run", "dev"],
                &["npm", "run", "dev"],
                true,
            ),
            (
                "pnpm forwarded",
                false,
                &["pnpm", "run", "dev", "--port=5174"],
                &["pnpm", "run", "dev"],
                &["pnpm", "run", "dev"],
                true,
            ),
            (
                "yarn forwarded",
                false,
                &["yarn", "run", "dev", "--port", "5174"],
                &["yarn", "run", "dev"],
                &["yarn", "run", "dev"],
                true,
            ),
            (
                "bun forwarded",
                false,
                &["bun", "run", "dev", "--port", "5174"],
                &["bun", "run", "dev"],
                &["bun", "run", "dev"],
                true,
            ),
            (
                "python positional",
                false,
                &["python", "-m", "http.server", "8000"],
                &["python", "-m", "http.server"],
                &["python", "-m", "http.server"],
                true,
            ),
            (
                "php artisan",
                false,
                &["php", "artisan", "serve", "--port=8000"],
                &["php", "artisan", "serve"],
                &["php", "artisan", "serve"],
                true,
            ),
            (
                "rails server",
                false,
                &["rails", "server", "-p", "3000"],
                &["rails", "server"],
                &["rails", "server"],
                true,
            ),
            (
                "unknown positional",
                false,
                &["mytool", "serve", "3000"],
                &["mytool", "serve", "4000"],
                &["mytool", "serve", "3000"],
                false,
            ),
            (
                "unknown named",
                false,
                &["mytool", "--port", "3000"],
                &["mytool", "--port", "4000"],
                &["mytool", "--port", "3000"],
                false,
            ),
            (
                "script semantics",
                false,
                &["npm", "run", "dev"],
                &["npm", "run", "build"],
                &["npm", "run", "dev"],
                false,
            ),
            (
                "build vs test",
                false,
                &["npm", "run", "build"],
                &["npm", "run", "test"],
                &["npm", "run", "build"],
                false,
            ),
            (
                "vite positional untouched",
                false,
                &["vite", "5174"],
                &["vite"],
                &["vite", "5174"],
                false,
            ),
            (
                "port out of range",
                false,
                &["vite", "--port=65536"],
                &["vite"],
                &["vite", "--port=65536"],
                false,
            ),
            (
                "python named flag untouched",
                false,
                &["python", "-m", "http.server", "--port", "8000"],
                &["python", "-m", "http.server"],
                &["python", "-m", "http.server", "--port", "8000"],
                false,
            ),
            (
                "python other number",
                false,
                &["python", "-m", "http.server", "--bind", "127.0.0.1", "8000"],
                &["python", "-m", "http.server", "--bind", "127.0.0.1"],
                &["python", "-m", "http.server", "--bind", "127.0.0.1", "8000"],
                false,
            ),
            (
                "unknown windows exe",
                true,
                &[r"C:\bin\mytool.exe", "--port", "3000"],
                &["c:/bin/mytool", "--port", "4000"],
                &["c:/bin/mytool", "--port", "3000"],
                false,
            ),
            (
                "windows relative path",
                true,
                &[r".\BIN\vite.CMD", r"..\專案\File"],
                &["./bin/vite.exe", "../專案/file"],
                &["./bin/vite", "../專案/file"],
                true,
            ),
            (
                "npm non-forwarded",
                false,
                &["npm", "run", "dev", "--port", "5174"],
                &["npm", "run", "dev"],
                &["npm", "run", "dev", "--port", "5174"],
                false,
            ),
            (
                "non-port value",
                false,
                &["vite", "--port", "abc"],
                &["vite"],
                &["vite", "--port", "abc"],
                false,
            ),
            (
                "windows path",
                true,
                &[r"C:\Tools\VITE.EXE", r"C:\專案\App"],
                &["c:/tools/vite.cmd", "c:/專案/app"],
                &["c:/tools/vite", "c:/專案/app"],
                true,
            ),
            (
                "quoted and Chinese",
                true,
                &["vite", "\"中文 服務\"", "中文", "--port=5174"],
                &["vite", "\"中文 服務\"", "中文"],
                &["vite", "\"中文 服務\"", "中文"],
                true,
            ),
            (
                "plain token untouched",
                true,
                &["vite", "--label=Foo\\Bar"],
                &["vite", "--label=foo/bar"],
                &["vite", "--label=Foo\\Bar"],
                false,
            ),
        ];
        for (name, windows, left, right, expected, same) in cases {
            assert_eq!(
                normalize_argv(&args(left), *windows),
                args(expected),
                "{name}"
            );
            let left_fingerprint = fingerprint_argv(&args(left), *windows);
            let right_fingerprint = fingerprint_argv(&args(right), *windows);
            assert_eq!(left_fingerprint == right_fingerprint, *same, "{name}");
        }
    }

    #[test]
    fn framing_and_fnv_are_stable() {
        assert_eq!(
            fnv_update(FNV_OFFSET_BASIS, b"hello"),
            0xa430_d846_80aa_bd0b
        );
        assert_ne!(
            fingerprint_argv(&args(&["ab", "c"]), false),
            fingerprint_argv(&args(&["a", "bc"]), false)
        );
        assert_ne!(
            fingerprint_argv(&args(&[]), false),
            fingerprint_argv(&args(&[""]), false)
        );
    }
}

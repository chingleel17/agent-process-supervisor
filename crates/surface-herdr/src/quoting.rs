//! 僅編碼 M0-S3 實測的 pwsh 與 Node 原生 argv 組合。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuoteError {
    UnsupportedShell,
    UnsupportedProgram,
    UnsafeArgument,
}

/// 第一個 token 必須是實測的 `node`，不能將此規則推廣為任意程序的 argv parser。
pub fn encode_pwsh_argv(shell: &str, argv: &[String]) -> Result<String, QuoteError> {
    if shell != "pwsh 7.6.9" {
        return Err(QuoteError::UnsupportedShell);
    }
    if argv.first().map(String::as_str) != Some("node") || argv.len() < 2 {
        return Err(QuoteError::UnsupportedProgram);
    }
    if argv.iter().any(|arg| arg.chars().any(char::is_control)) {
        return Err(QuoteError::UnsafeArgument);
    }
    // M0-S3 以裸 `node` 執行命令，只對傳給 Node 的引數逐一加引號。
    Ok(format!(
        "node {}",
        argv.iter()
            .skip(1)
            .map(|arg| format!("'{}'", arg.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(" ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pwsh_node_arguments_round_trip_observed_special_values() {
        let args = [
            "node",
            "two words",
            "a\"b",
            "tick`mark",
            "$dollar",
            "繁體中文",
            "O'Brien",
            "x;y",
            "a&b",
            r"C:\path with space\",
            "",
        ];
        let argv: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let text = encode_pwsh_argv("pwsh 7.6.9", &argv).unwrap();
        assert_eq!(
            text,
            "node 'two words' 'a\"b' 'tick`mark' '$dollar' '繁體中文' 'O''Brien' 'x;y' 'a&b' 'C:\\path with space\\' ''"
        );
        // M0-S3 的 Node argv-echo fixture 已觀察到上述 token 順序及原值。
    }

    #[test]
    fn unknown_shell_program_and_control_characters_are_rejected() {
        let args = vec!["node".into(), "safe".into()];
        assert_eq!(
            encode_pwsh_argv("cmd.exe", &args),
            Err(QuoteError::UnsupportedShell)
        );
        assert_eq!(
            encode_pwsh_argv("pwsh 7.5", &args),
            Err(QuoteError::UnsupportedShell)
        );
        assert_eq!(
            encode_pwsh_argv("pwsh 7.6.9", &["npm".into()]),
            Err(QuoteError::UnsupportedProgram)
        );
        for bad in ["a\n", "a\r", "a\0", "a\t", "\u{7f}"] {
            assert_eq!(
                encode_pwsh_argv("pwsh 7.6.9", &["node".into(), bad.into()]),
                Err(QuoteError::UnsafeArgument)
            );
        }
    }
}

//! 對外顯示命令、日誌、事件與錯誤訊息前的機密遮罩。

const MASK: &str = "***";

/// 旗標與文字欄位的名稱；連字號及底線視為同一種分隔符。
const SECRET_KEYS: &[&str] = &[
    "token",
    "access_token",
    "refresh_token",
    "auth_token",
    "password",
    "passwd",
    "pwd",
    "api_key",
    "apikey",
    "secret",
    "client_secret",
    "secret_key",
    "key",
];

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

fn is_secret_key(name: &str) -> bool {
    SECRET_KEYS.iter().any(|key| {
        name.len() == key.len()
            && name.bytes().zip(key.bytes()).all(|(left, right)| {
                left.eq_ignore_ascii_case(&right)
                    || matches!((left, right), (b'-', b'_') | (b'_', b'-'))
            })
    })
}

fn value_end(text: &str, start: usize) -> usize {
    let value = &text[start..];
    start
        + value
            .find(|ch: char| {
                ch.is_whitespace()
                    || matches!(ch, '&' | '#' | ',' | ';' | ')' | ']' | '}' | '\'' | '"')
            })
            .unwrap_or(value.len())
}

fn value_span(text: &str, start: usize) -> Option<(usize, usize)> {
    if let Some(quote @ (b'\'' | b'"')) = text.as_bytes().get(start).copied() {
        let content_start = start + 1;
        let end = text[content_start..]
            .find(char::from(quote))
            .map_or(text.len(), |offset| content_start + offset);
        Some((content_start, end))
    } else {
        let end = value_end(text, start);
        (end > start).then_some((start, end))
    }
}

/// 遮罩 argv 中的機密旗標及其值，保留原本的參數數量與順序。
pub fn redact_argv(argv: &[String]) -> Vec<String> {
    let mut result = Vec::with_capacity(argv.len());
    let mut mask_next = false;
    for arg in argv {
        if mask_next && !arg.starts_with("--") {
            result.push(MASK.to_owned());
            mask_next = false;
            continue;
        }
        mask_next = false;
        if let Some(flag) = arg.strip_prefix("--") {
            let name = flag.split_once('=').map_or(flag, |(name, _)| name);
            if is_secret_key(name) {
                if arg.contains('=') {
                    result.push(format!("--{name}={MASK}"));
                } else {
                    result.push(arg.clone());
                    mask_next = true;
                }
                continue;
            }
        }
        result.push(redact_text(arg));
    }
    result
}

/// 遮罩一般文字中的 key=value、Bearer、URL 帳密與 query 參數。
/// 呼叫端應在輸出日誌、事件或錯誤訊息前使用此函式。
pub fn redact_text(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut result = String::with_capacity(text.len());
    let mut copied = 0;
    let mut index = 0;

    while index < bytes.len() {
        // 只在 URL 的 authority 區段內尋找 user:password@。
        if text[index..].starts_with("://") {
            let authority_start = index + 3;
            let authority_end = authority_start
                + text[authority_start..]
                    .find(|ch: char| ch.is_whitespace() || matches!(ch, '/' | '?' | '#'))
                    .unwrap_or(text.len() - authority_start);
            if let Some(at) = text[authority_start..authority_end].rfind('@') {
                let user_info_end = authority_start + at;
                if let Some(colon) = text[authority_start..user_info_end].find(':') {
                    let secret_start = authority_start + colon + 1;
                    result.push_str(&text[copied..secret_start]);
                    result.push_str(MASK);
                    copied = user_info_end;
                    index = user_info_end;
                    continue;
                }
            }
        }

        if bytes[index].is_ascii_alphabetic()
            && (index == 0
                || !is_name_byte(bytes[index - 1])
                || index >= 2
                    && &bytes[index - 2..index] == b"--"
                    && (index == 2 || !is_name_byte(bytes[index - 3])))
        {
            let mut name_end = index + 1;
            while name_end < bytes.len() && is_name_byte(bytes[name_end]) {
                name_end += 1;
            }
            let name = &text[index..name_end];
            if name.eq_ignore_ascii_case("authorization") && bytes.get(name_end) == Some(&b':') {
                let mut bearer_start = name_end + 1;
                while bytes.get(bearer_start).is_some_and(u8::is_ascii_whitespace) {
                    bearer_start += 1;
                }
                let bearer_end = bearer_start + "Bearer".len();
                if text
                    .get(bearer_start..bearer_end)
                    .is_some_and(|word| word.eq_ignore_ascii_case("Bearer"))
                    && bytes.get(bearer_end).is_some_and(u8::is_ascii_whitespace)
                {
                    let mut secret_start = bearer_end;
                    while bytes.get(secret_start).is_some_and(u8::is_ascii_whitespace) {
                        secret_start += 1;
                    }
                    if let Some((secret_start, secret_end)) = value_span(text, secret_start) {
                        result.push_str(&text[copied..secret_start]);
                        result.push_str(MASK);
                        copied = secret_end;
                        index = secret_end;
                        continue;
                    }
                }
            }
            if is_secret_key(name) && matches!(bytes.get(name_end), Some(b'=' | b':')) {
                let mut secret_start = name_end + 1;
                while bytes.get(secret_start).is_some_and(u8::is_ascii_whitespace) {
                    secret_start += 1;
                }
                if let Some((secret_start, secret_end)) = value_span(text, secret_start) {
                    result.push_str(&text[copied..secret_start]);
                    result.push_str(MASK);
                    copied = secret_end;
                    index = secret_end;
                    continue;
                }
            }
            index = name_end;
        } else {
            index += text[index..]
                .chars()
                .next()
                .expect("有效的 UTF-8 邊界")
                .len_utf8();
        }
    }
    result.push_str(&text[copied..]);
    result
}

#[cfg(test)]
mod tests {
    use super::{redact_argv, redact_text};

    #[test]
    fn argv_cases() {
        let cases: &[(&[&str], &[&str])] = &[
            (&["run", "--token=abc123"], &["run", "--token=***"]),
            (&["--token", "abc123"], &["--token", "***"]),
            (&["--password", "中文字 密碼"], &["--password", "***"]),
            (
                &["--api-key=私密值", "--secret", "shh"],
                &["--api-key=***", "--secret", "***"],
            ),
            (
                &["--ACCESS_TOKEN=abc", "--client_secret", "xyz"],
                &["--ACCESS_TOKEN=***", "--client_secret", "***"],
            ),
            (&["--token", "--verbose"], &["--token", "--verbose"]),
            (
                &["--tokenizer=bert", "--keychain", "normal"],
                &["--tokenizer=bert", "--keychain", "normal"],
            ),
            (
                &["https://alice:pass@example.test/?api_key=foo"],
                &["https://alice:***@example.test/?api_key=***"],
            ),
        ];
        for &(input, expected) in cases {
            let argv: Vec<_> = input.iter().map(|arg| (*arg).to_owned()).collect();
            assert_eq!(redact_argv(&argv), expected, "argv: {input:?}");
        }
    }

    #[test]
    fn text_cases() {
        let cases = [
            ("啟動失敗 token=中文機密", "啟動失敗 token=***"),
            ("password: '中 文'，重試", "password: '***'，重試"),
            ("API_KEY=abc; secret=def, ok", "API_KEY=***; secret=***, ok"),
            (
                "Authorization: Bearer abc.def-ghi",
                "Authorization: Bearer ***",
            ),
            (
                "Authorization: Bearer \"abc def\"",
                "Authorization: Bearer \"***\"",
            ),
            (
                "authorization: bearer 秘密值\n下一行",
                "authorization: bearer ***\n下一行",
            ),
            (
                "https://user:密碼@example.test/path",
                "https://user:***@example.test/path",
            ),
            (
                "https://host.test/?token=abc&key=xyz#錨點",
                "https://host.test/?token=***&key=***#錨點",
            ),
            (
                "連線 https://alice:p%40ss@example.test/?token=abc&mode=dev",
                "連線 https://alice:***@example.test/?token=***&mode=dev",
            ),
            (
                "https://host.test/?access-token=a%20b&mode=dev",
                "https://host.test/?access-token=***&mode=dev",
            ),
            (
                "tokenizer=bert&monkey=banana",
                "tokenizer=bert&monkey=banana",
            ),
            (
                "執行 --token=private --api-key=private",
                "執行 --token=*** --api-key=***",
            ),
            ("Authorization: Basic abc", "Authorization: Basic abc"),
            (
                "Authorization: Bearer abc, status=ok",
                "Authorization: Bearer ***, status=ok",
            ),
            (
                "bearerish=abc API_KEYCHAIN=normal",
                "bearerish=abc API_KEYCHAIN=normal",
            ),
            ("正常中文內容與 emoji 🎈", "正常中文內容與 emoji 🎈"),
        ];
        for (input, expected) in cases {
            assert_eq!(redact_text(input), expected, "text: {input}");
        }
    }
}

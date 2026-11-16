//! 由專案識別產生可重現的 Herdr 工作區標籤。

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const LABEL_VERSION: &[u8] = b"agent-proc-herdr-label-v1\0";
const MAX_SLUG_BYTES: usize = 24;

/// 固定格式 `agent-proc:<slug>:<hash12>`；雜湊不是停止授權或身分證據。
pub fn workspace_label(project_id: &str) -> String {
    let basename = project_id
        .rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or("");
    let mut slug = String::new();
    for ch in basename.chars() {
        let ch = if ch.is_alphanumeric() || matches!(ch, '_' | '-') {
            ch
        } else {
            '-'
        };
        if ch == '-' && (slug.is_empty() || slug.ends_with('-')) {
            continue;
        }
        if slug.len() + ch.len_utf8() > MAX_SLUG_BYTES {
            break;
        }
        slug.push(ch);
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "project" } else { slug };
    let mut hash = FNV_OFFSET;
    for byte in LABEL_VERSION.iter().chain(project_id.as_bytes()) {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME);
    }
    format!("agent-proc:{slug}:{:012x}", hash & 0x0000_ffff_ffff_ffff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_preserves_chinese_and_replaces_spaces_and_special_characters() {
        let label = workspace_label("C:/專案 A/.hidden#_B");
        assert!(label.starts_with("agent-proc:hidden-_B:"));
        assert!(workspace_label("C:/專案 A/").starts_with("agent-proc:專案-A:"));
        assert!(workspace_label("/").starts_with("agent-proc:project:"));
        assert!(workspace_label("/!!!").starts_with("agent-proc:project:"));
    }

    #[test]
    fn label_truncates_at_utf8_boundary_and_keeps_project_hash_distinct() {
        let first = workspace_label("/repo/繁體中文專案非常非常長甲");
        let second = workspace_label("/repo/繁體中文專案非常非常長乙");
        assert!(first.starts_with("agent-proc:繁體中文專案非常:"));
        assert_ne!(first, second);
        assert!(first.len() <= 48);
        assert_eq!(
            workspace_label("/repo/a b--c"),
            workspace_label("/repo/a b--c")
        );
    }

    #[test]
    fn label_hash_is_versioned_and_stable() {
        let label = workspace_label("c:/work/app");
        assert_eq!(label, "agent-proc:app:b4dfdff9c2f3");
        assert_eq!(label.rsplit(':').next().unwrap().len(), 12);
        assert_ne!(label, workspace_label("c:/other/app"));
    }
}

//! Pure, case-sensitive routing helpers; availability and admission are separate.
use omniroute_core::types::ProviderKind;

pub fn split_model(requested: &str) -> Option<(ProviderKind, &str)> {
    let (prefix, model) = requested.split_once('/')?;
    if model.is_empty() {
        return None;
    }
    Some((ProviderKind::from_model_prefix(prefix)?, model))
}

/// OmniRoute model access patterns use literal matching and '*'. Other pattern
/// syntax is not interpreted as regexp; work/memory are bounded by input size.
pub fn wildcard(value: &str, pattern: &str) -> bool {
    glob(value, pattern, false)
}
pub fn key_allow_match(value: &str, pattern: &str) -> bool {
    if pattern.ends_with("/*") && value.starts_with(&pattern[..pattern.len() - 1]) {
        // For nested foreign providers in a gateway, absence of Node's complete
        // provider map must narrow a grant, never widen it.
        let rest = &value[pattern.len() - 1..];
        return !rest.is_empty() && rest.matches('/').count() <= 1;
    }
    let mut v = value.split('/');
    for p in pattern.split('/') {
        if !v.next().is_some_and(|s| wildcard(s, p)) {
            return false;
        }
    }
    v.next().is_none()
}
pub fn exposure_match(value: &str, pattern: &str) -> bool {
    glob(
        &value.to_ascii_lowercase(),
        &pattern.to_ascii_lowercase(),
        true,
    )
}
fn glob(value: &str, pattern: &str, question: bool) -> bool {
    if value.len() > 512 || pattern.len() > 512 {
        return false;
    }
    let (s, p) = (value.as_bytes(), pattern.as_bytes());
    let (mut i, mut j, mut star, mut start) = (0, 0, None, 0);
    while i < s.len() {
        if j < p.len() && p[j] != b'*' && (p[j] == s[i] || (question && p[j] == b'?')) {
            i += 1;
            j += 1;
        } else if j < p.len() && p[j] == b'*' {
            star = Some(j);
            j += 1;
            start = i;
        } else if let Some(pos) = star {
            start += 1;
            i = start;
            j = pos + 1;
        } else {
            return false;
        }
    }
    p[j..].iter().all(|&b| b == b'*')
}
pub fn connection_excludes(exclusions: &[String], model: &str) -> bool {
    let stripped = model.strip_suffix("[1m]").unwrap_or(model);
    [
        model,
        stripped,
        stripped.rsplit('/').next().unwrap_or(stripped),
    ]
    .iter()
    .any(|v| {
        exclusions.iter().any(|pattern| {
            let p = pattern.trim();
            !p.is_empty() && p != "**" && (p.len() > 512 || exposure_match(v, p))
        })
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_nested_ids() {
        assert_eq!(
            split_model("cx/vendor/model"),
            Some((ProviderKind::Codex, "vendor/model"))
        );
        for bad in ["bare", "/model", "unknown/model", "kr/"] {
            assert_eq!(split_model(bad), None)
        }
    }
    #[test]
    fn glob_is_anchored_and_literal() {
        assert!(wildcard("cx/pro-v1", "cx/*v*"));
        assert!(!wildcard("xx/cx/pro", "cx/*"));
        assert!(!wildcard("a0b", "a.b"));
        assert!(connection_excludes(
            &["  PrIvAtE-?  ".into()],
            "nested/private-x[1m]"
        ));
        assert!(!connection_excludes(&["private-?".into()], "private-xy"));
        assert!(connection_excludes(
            &["private-*".into()],
            "v/private-x[1m]"
        ));
    }
}

//! Pure model resolution. Registry availability and authorization are separate checks.
use omniroute_core::types::ProviderKind;

pub fn split_model(requested: &str) -> Option<(ProviderKind, &str)> {
    let (prefix, model) = requested.split_once('/')?;
    if model.is_empty() {
        return None;
    }
    Some((ProviderKind::from_model_prefix(prefix)?, model))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_preserve_nested_upstream_identifiers() {
        assert_eq!(
            split_model("cx/vendor/model"),
            Some((ProviderKind::Codex, "vendor/model"))
        );
        for bad in ["bare", "/model", "unknown/model", "kr/"] {
            assert_eq!(split_model(bad), None);
        }
    }
}

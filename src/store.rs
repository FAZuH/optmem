//! Named store identifiers shared by storage, CLI and HTTP bindings.

use crate::Error;
use crate::Result;

/// Validate an explicit store name: `[A-Za-z0-9._-]` segments joined by `/`.
/// Empty, `.` and `..` segments are rejected. The default store has no name and
/// is addressed by omitting the name instead of passing an empty string.
pub fn validate(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::Invalid(
            "Store name must not be empty; omit the name for the default store.".into(),
        ));
    }
    for segment in name.split('/') {
        if segment.is_empty() {
            return Err(Error::Invalid(format!(
                "Invalid store name '{name}': segments must not be empty."
            )));
        }
        if segment == "." || segment == ".." {
            return Err(Error::Invalid(format!(
                "Invalid store name '{name}': '.' and '..' segments are not allowed."
            )));
        }
        if !segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(Error::Invalid(format!(
                "Invalid store name '{name}': use only letters, digits, '.', '_' and '-' in each segment."
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate;

    #[test]
    fn accepts_well_formed_named_stores() {
        for name in [
            "work",
            "alpha-1",
            "team_project.v2",
            "org/project",
            "a/b/c-d.e_f",
            "..hidden",
            "a..b",
        ] {
            assert!(validate(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn rejects_empty_dot_and_illegal_segments() {
        for name in [
            "", "/", "/work", "work/", "a//b", ".", "..", "a/./b", "a/../b", "a b", "work!",
            "wörk", "a:b", "a\\b", "a%2eb",
        ] {
            assert!(validate(name).is_err(), "{name}");
        }
    }
}

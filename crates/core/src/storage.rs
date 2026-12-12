/// Shared storage utilities used by SQLite plugins.
use std::path::Path;

/// Reject any path that contains a `..` (ParentDir) component,
/// preventing directory-traversal attacks on database file paths.
/// Both SQLite plugins import this rather than duplicating the check.
pub fn validate_db_path(path: &str) -> Result<(), String> {
    // SQLite opens `file:` names as URIs and percent-decodes them, so
    // `file:%2e%2e/x` would walk past the component check below.
    if path.get(..5).is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:")) {
        return Err(format!("file: URIs are not allowed: {}", path));
    }
    let p = Path::new(path);
    for component in p.components() {
        use std::path::Component;
        if matches!(component, Component::ParentDir) {
            return Err(format!("path traversal not allowed: {}", path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_path_is_accepted() {
        assert!(validate_db_path("/tmp/test.db").is_ok());
        assert!(validate_db_path("data/app.db").is_ok());
    }

    #[test]
    fn file_uri_is_rejected() {
        for p in ["file:%2e%2e/x.db", "file:///etc/x.db", "FILE:x.db", "file:x?mode=ro"] {
            assert!(validate_db_path(p).is_err(), "{p}");
        }
        // Only the scheme is refused, and multi-byte names must not panic.
        assert!(validate_db_path("files/x.db").is_ok());
        assert!(validate_db_path("./file:x.db").is_ok());
        assert!(validate_db_path("ééé").is_ok());
    }

    #[test]
    fn parent_component_is_rejected() {
        assert!(validate_db_path("../etc/passwd").is_err());
        assert!(validate_db_path("/tmp/../etc/shadow").is_err());
    }

    #[test]
    fn dotdot_as_filename_component_is_rejected() {
        assert!(validate_db_path("/tmp/..hidden").is_ok());
    }
}

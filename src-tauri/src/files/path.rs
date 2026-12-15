use crate::error::error_with_details;
use anyhow::Result;
use serde_json::json;

const MAX_PATH_BYTES: usize = 8192;

fn invalid(field: &str, value: &str, message: &'static str) -> anyhow::Error {
    error_with_details(
        "INVALID_ARGUMENT",
        message,
        json!({"field": field, "path": value}),
    )
}

fn segments(value: &str) -> Vec<&str> {
    value
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect()
}

pub(crate) fn resolve_input_path(root: &str, path: &str) -> Result<String> {
    if path.is_empty() || path.len() > MAX_PATH_BYTES || path.contains(['\0', '\\']) {
        return Err(invalid(
            "path",
            path,
            "path must be a POSIX path without NUL or backslashes and at most 8192 bytes",
        ));
    }
    if path.split('/').any(|part| part == "..") {
        return Err(invalid("path", path, "path must not contain .. segments"));
    }
    if path.starts_with('~') {
        return Err(invalid(
            "path",
            path,
            "Home directory expansion is not supported",
        ));
    }
    if path.starts_with('/') {
        let parts = segments(path);
        return Ok(if parts.is_empty() {
            "/".into()
        } else {
            format!("/{}", parts.join("/"))
        });
    }
    if !root.starts_with('/')
        || root.len() > MAX_PATH_BYTES
        || root.contains(['\0', '\\'])
        || root.split('/').any(|part| part == "..")
    {
        return Err(invalid(
            "root",
            root,
            "Server root must be an absolute POSIX path without ..",
        ));
    }
    let mut parts = segments(root);
    parts.extend(segments(path));
    Ok(if parts.is_empty() {
        "/".into()
    } else {
        format!("/{}", parts.join("/"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_relative_paths_against_root() {
        for (input, expected) in [
            (".", "/srv/project"),
            ("main.py", "/srv/project/main.py"),
            ("./main.py", "/srv/project/main.py"),
            ("src/main.py", "/srv/project/src/main.py"),
            ("/srv/project/main.py", "/srv/project/main.py"),
            ("/etc/passwd", "/etc/passwd"),
            ("src//main.py", "/srv/project/src/main.py"),
            ("./src/./main.py", "/srv/project/src/main.py"),
        ] {
            assert_eq!(
                resolve_input_path("/srv/project", input).unwrap(),
                expected,
                "{input:?}"
            );
        }
        assert_eq!(
            resolve_input_path("/srv/project/", "main.py").unwrap(),
            "/srv/project/main.py"
        );
        assert_eq!(resolve_input_path("/", "main.py").unwrap(), "/main.py");
        assert_eq!(resolve_input_path("/", ".").unwrap(), "/");
        assert_eq!(resolve_input_path("/", "/").unwrap(), "/");
    }

    #[test]
    fn rejects_unsafe_or_unsupported_paths() {
        for input in [
            "",
            "../main.py",
            "src/../main.py",
            "~/main.py",
            "src\\main.py",
            "a\0b",
        ] {
            assert!(
                resolve_input_path("/srv/project", input).is_err(),
                "{input:?}"
            );
        }
        assert!(resolve_input_path("/srv/project", &"/".repeat(8193)).is_err());
        assert!(resolve_input_path("relative", "main.py").is_err());
    }
}
